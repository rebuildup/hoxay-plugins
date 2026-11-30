/**
 * TS↔Rust output-parity diff harness for rebuildup.mcp
 * (Issue #332).
 *
 * Modeled on scripts/diff-handoff.ts (#330) / diff-automations.ts
 * (#329). The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/mcp` + `packages` at HEAD (the TS
 * tree is still present pre-removal) into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/mcp/src/cli.ts` / `src/tui.ts` and the shipped
 * `plugins/mcp/bin/mcp` against IDENTICAL fixtures:
 *
 *   - per-side fake herdr sockets serving session.snapshot /
 *     agent.list / agent.get / agent.read / workspace.create plus a
 *     long-lived `events.subscribe` connection (push/drop/error-frame
 *     controls); every request is recorded for comparison,
 *   - per-side fixture SIBLING plugins (conversations, git, projects,
 *     usage, controls, handoff) discovered through the real
 *     sibling-plugin resolution path: TS resolves
 *     `<tsRoot>/plugins/<dir>` (HERDR_PLUGIN_ROOT=<tsRoot>/plugins/mcp),
 *     Rust resolves `<rsSide>/plugroot/<dir>`
 *     (HERDR_PLUGIN_ROOT=<rsSide>/plugroot/mcp). Each fixture echoes
 *     its argv as JSON so the exact CLI flag mapping is compared,
 *   - per-side fake `herdr` CLI on HERDR_BIN_PATH answering
 *     `plugin list --json` with an empty plugin list (the
 *     discover_via_herdr fallback stays honest and identical),
 *   - an interactive MCP stdio session runner: newline-delimited
 *     JSON-RPC 2.0 requests are issued sequentially and responses
 *     collected by id; notifications/malformed lines verify the
 *     protocol edge cases.
 *
 * Every step's stdout/stderr/exit plus recorded socket calls and the
 * serve session transcript are compared after sorting object keys and
 * normalizing volatile values: ISO timestamps (per-path value
 * versioning, same rationale as diff-handoff), `sub-<n>-<rand>`
 * subscription ids, tmp paths, runtime transport text.
 *
 * Usage:
 *   bun scripts/diff-mcp.ts [--ts-commit <sha>] [--keep] [--only <substr>]
 *
 * Defaults: --ts-commit = HEAD while the TS implementation still
 * exists. Exits non-zero on any diff.
 * Documented in docs/research/mcp-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { mcpBinary } from "../tests/helpers/mcp-bin";
import { herdrSocketEndpoint, testEnv } from "../tests/helpers/test-env";

const REPO_ROOT = path.join(import.meta.dir, "..");

// --- args -----------------------------------------------------------------

const args = process.argv.slice(2);
function argValue(flag: string): string | undefined {
  const i = args.indexOf(flag);
  return i === -1 ? undefined : args[i + 1];
}
const keepTmp = args.includes("--keep");
const onlyFilter = argValue("--only");

// --- resolve TS commit ----------------------------------------------------

function git(...gitArgs: string[]): string {
  const out = spawnSync("git", gitArgs, { cwd: REPO_ROOT, encoding: "utf8" });
  if (out.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")} failed: ${out.stderr}`);
  }
  return (out.stdout ?? "").trim();
}

// The commit that deleted plugins/mcp/src/cli.ts; its parent still has
// the full TS implementation. While the TS tree is still present
// (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/mcp/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "mcp-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/mcp", "packages"], {
    cwd: REPO_ROOT,
    encoding: null,
    maxBuffer: 64 * 1024 * 1024,
  });
  if (archive.status !== 0) {
    throw new Error(`git archive ${tsCommit} failed: ${archive.stderr}`);
  }
  const tar = spawnSync("tar", ["-x", "-C", tsRoot], {
    input: archive.stdout as Buffer,
    encoding: null,
  });
  if (tar.status !== 0) throw new Error(`tar extract failed: ${tar.stderr}`);
}
const tsCli = path.join(tsRoot, "plugins/mcp/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/mcp/src/tui.ts");
const rustBin = mcpBinary();

// --- fixture sibling plugins ------------------------------------------------
//
// mcp resolves sibling plugin roots at ../<dir> relative to its own
// root (or HERDR_MCP_ROOT_<NAME> overrides). Both runtimes get
// IDENTICAL fixtures; each echoes its argv so the tools/* → CLI flag
// mapping is diffed verbatim. HERDR_FIXTURE_FAIL / HERDR_FIXTURE_FAIL_JSON
// (inherited by the child — they are not HERDR_PLUGIN_*) switch a
// fixture into the two pluginCommand failure modes.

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
// Fixture ${name} for the mcp parity harness.
const name = ${JSON.stringify(name)};
const argv = process.argv.slice(2);
if (process.env.HERDR_FIXTURE_FAIL === name) {
  process.stderr.write(JSON.stringify({ ok: false, error: { kind: "fixture_stderr", message: name + " stderr failure" } }) + "\\n");
  process.exit(3);
}
if (process.env.HERDR_FIXTURE_FAIL_JSON === name) {
  process.stdout.write(JSON.stringify({ ok: false, error: { kind: "fixture_json", message: name + " json failure" } }) + "\\n");
  process.exit(0);
}
process.stdout.write(JSON.stringify({ ok: true, fixture: name, argv }) + "\\n");
`;
}

function writeFixturePlugin(
  pluginsDir: string,
  dir: string,
  pluginId: string,
  cliSource: string,
): void {
  const root = path.join(pluginsDir, dir);
  mkdirSync(path.join(root, "src"), { recursive: true });
  writeFileSync(
    path.join(root, "herdr-plugin.toml"),
    `id = "${pluginId}"\nname = "${dir} fixture"\nversion = "0.0.0"\n`,
  );
  const cliPath = path.join(root, "src", "cli.ts");
  writeFileSync(cliPath, cliSource);
  chmodSync(cliPath, 0o755);
}

function writeAllFixtures(pluginsDir: string): void {
  for (const [dir, id] of FIXTURE_NAMES) {
    writeFixturePlugin(pluginsDir, dir, id, fixtureSource(dir));
  }
}

// TS side: fixtures live next to the extracted plugins/mcp.
writeAllFixtures(path.join(tsRoot, "plugins"));

// Rust side: <side>/plugroot/mcp is HERDR_PLUGIN_ROOT; its parent
// supplies the sibling dirs.
function makePlugRoot(sideDir: string): string {
  const plugroot = path.join(sideDir, "plugroot");
  mkdirSync(path.join(plugroot, "mcp"), { recursive: true });
  writeAllFixtures(plugroot);
  return path.join(plugroot, "mcp");
}

// --- fake herdr CLI (HERDR_BIN_PATH → discover_via_herdr) --------------------

const FAKE_HERDR_CLI = `#!/usr/bin/env bun
const args = process.argv.slice(2);
if (args[0] === "plugin" && args[1] === "list") {
  process.stdout.write(JSON.stringify({ plugins: [] }) + "\\n");
  process.exit(0);
}
process.stdout.write(JSON.stringify({ error: { code: "usage", message: "fake herdr cli" } }) + "\\n");
process.exit(0);
`;

function writeFakeHerdrCli(dir: string): string {
  mkdirSync(dir, { recursive: true });
  const p = path.join(dir, "fake-herdr");
  writeFileSync(p, FAKE_HERDR_CLI);
  chmodSync(p, 0o755);
  return p;
}

// --- fake herdr socket (RPC + events.subscribe) ------------------------------

interface FakeCall {
  method: string;
  params: unknown;
}

interface SubConn {
  id: string;
  subscriptions: Array<Record<string, unknown>>;
  conn: net.Socket;
}

interface FakeHerdr {
  socketPath: string;
  calls: FakeCall[];
  subs: SubConn[];
  push: (event: string, data: unknown) => void;
  dropAll: () => void;
  sendSubscriptionError: (code: string, message: string) => void;
  close: () => Promise<void>;
}

const AGENT_SESSION_1 = {
  source: "diff-fixture",
  agent: "claude",
  kind: "session",
  value: "sess-fixture-1",
};
const AGENT_SESSION_2 = {
  source: "diff-fixture",
  agent: "codex",
  kind: "session",
  value: "sess-fixture-2",
};

function agentRecord(
  paneId: string,
  workspaceId: string,
  tabId: string,
  agent: string,
  status: string,
  seq: number,
  agentSession: unknown,
) {
  return {
    pane_id: paneId,
    workspace_id: workspaceId,
    tab_id: tabId,
    agent,
    agent_status: status,
    state_change_seq: seq,
    agent_session: agentSession,
    interactive_ready: true,
    launch_pending: false,
    cwd: "/fixture/cwd",
  };
}

// Wire format: `agents` is an ARRAY (normalized to a map by both
// clients — packages/herdr-client commands.ts / events.rs).
const PANES = [
  { pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1", cwd: "/fixture/cwd" },
  { pane_id: "pane-2", workspace_id: "ws-1", tab_id: "tab-1", cwd: "/fixture/cwd" },
  { pane_id: "pane-3", workspace_id: "ws-2", tab_id: "tab-2", cwd: "/fixture/cwd2" },
];
const AGENTS = [
  agentRecord("pane-1", "ws-1", "tab-1", "claude", "idle", 7, AGENT_SESSION_1),
  agentRecord("pane-2", "ws-1", "tab-1", "codex", "working", 9, AGENT_SESSION_2),
];

const snapshotPayload = () => ({
  snapshot: {
    session: { name: "mcp-diff" },
    workspaces: [
      { workspace_id: "ws-1", title: "main" },
      { workspace_id: "ws-2", title: "side" },
    ],
    tabs: [
      { tab_id: "tab-1", workspace_id: "ws-1" },
      { tab_id: "tab-2", workspace_id: "ws-2" },
    ],
    panes: PANES,
    agents: AGENTS,
  },
});

async function makeFakeHerdr(sockDir: string): Promise<FakeHerdr> {
  const calls: FakeCall[] = [];
  const subs: SubConn[] = [];
  const socketPath = path.join(sockDir, "herdr.sock");
  mkdirSync(sockDir, { recursive: true });

  const rpcError = (code: string, message: string) => ({ code, message });

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "session.snapshot":
        return { result: snapshotPayload() };
      case "agent.list":
        return { result: { agents: AGENTS } };
      case "agent.get": {
        const target = String(params.target ?? "");
        const agent = AGENTS.find((a) => a.pane_id === target || a.agent === target);
        if (!agent) {
          return {
            error: rpcError("agent_not_found", `no agent for target: ${params.target}`),
          };
        }
        return { result: { type: "agent_info", agent } };
      }
      case "agent.read":
        return {
          result: {
            type: "agent_read",
            read: {
              pane_id: params.target,
              source: params.source ?? "recent",
              format: params.format ?? "text",
              text: "fake scrollback for parity",
              truncated: false,
            },
          },
        };
      case "workspace.create":
        return {
          result: {
            type: "workspace_created",
            workspace: { workspace_id: "ws-new-1" },
            tab: { tab_id: "tab-new-1", workspace_id: "ws-new-1" },
            root_pane: { pane_id: "pane-new-1", workspace_id: "ws-new-1" },
          },
        };
      case "plugin.pane.open":
        return {
          result: {
            type: "pane_opened",
            pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
          },
        };
      default:
        return { error: rpcError("method_not_found", `unknown method: ${method}`) };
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
        if (message.method === "events.subscribe") {
          subs.push({
            id: message.id ?? "",
            subscriptions: (params.subscriptions ?? []) as Array<Record<string, unknown>>,
            conn,
          });
          conn.write(`${JSON.stringify({ id: message.id, result: { started: true } })}\n`);
          continue;
        }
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
    subs,
    push(event, data) {
      const line = `${JSON.stringify({ event, data })}\n`;
      for (const sub of subs) {
        if (!sub.conn.destroyed) sub.conn.write(line);
      }
    },
    dropAll() {
      for (const sub of subs.splice(0)) {
        sub.conn.destroy();
      }
    },
    sendSubscriptionError(code, message) {
      for (const sub of subs) {
        if (!sub.conn.destroyed) {
          sub.conn.write(`${JSON.stringify({ id: sub.id, error: { code, message } })}\n`);
        }
      }
    },
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}

// --- normalization ----------------------------------------------------------

function safeRealpath(p: string): string {
  try {
    return realpathSync(p);
  } catch {
    return p;
  }
}

let scrubReplacements: [string, string][] = [];
function scrubPathsInit() {
  const candidates = [
    tsRoot,
    safeRealpath(tsRoot),
    tsCli,
    tsTui,
    rustBin,
    safeRealpath(rustBin),
    ...[tsSide, rsSide].flatMap((d) => [
      d.stateDir,
      d.plugroot,
      d.xdgDir,
      d.homeDir,
      d.sockDir,
      d.herdrCliDir,
      d.cwd,
      path.join(d.xdgDir, "herdr"),
    ]),
    ...fakes.flatMap((f) => [path.dirname(f.socketPath)]),
  ];
  const scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
  scrubReplacements = scrubPaths.map((p) => [p, "<tmp>"] as [string, string]);
}

function scrubString(s: string): string {
  let out = s;
  for (const [from, to] of scrubReplacements) {
    if (out.includes(from)) out = out.split(from).join(to);
  }
  return (
    out
      // Usage/help strings name the invocation differently per runtime.
      .split("bun run src/cli.ts")
      .join("mcp")
      .split("bun src/cli.ts")
      .join("mcp")
      .split("bun run src/tui.ts")
      .join("mcp tui")
      .split("bun src/tui.ts")
      .join("mcp tui")
      // Rust ClientError Display prefixes `io: `; node errors don't.
      .replace(/\bio: /g, "")
      // Transport error text is runtime-specific.
      .replace(/connect \S+?: No such file or directory \(os error \d+\)/g, "connect <err>")
      .replace(/ENOENT: no such file or directory, connect \S+/g, "connect <err>")
      .replace(/path must be shorter than SUN_LEN/g, "connect <err>")
      .replace(/connect ENOENT [^\s)]+/g, "connect <err>")
      .replace(/connect EINVAL [^\s)]+/g, "connect <err>")
      .replace(/connect ECONNREFUSED [^\s)]+/g, "connect <err>")
      .replace(/ENOENT: no such file or directory, posix_spawn '\S*'/g, "spawn <err>")
      .replace(/spawn \S+ ENOENT/g, "spawn <err>")
      .replace(/No such file or directory \(os error \d+\)/g, "<io>")
      // Bun/node spawn error phrasing for `bun run` differs.
      .replace(/Executable not found in \$PATH: "bun"/g, "spawn <err>")
      // Plugin CLI timeout phrasing.
      .replace(/plugin CLI timed out after \d+ms/g, "plugin CLI timed out")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;
const SUB_ID_RE = /\bsub-\d+-[0-9a-z]+\b/g;

type SideNormalizer = (value: unknown, path?: string) => unknown;

function makeNormalizer(): SideNormalizer {
  const subMap = new Map<string, string>();
  // Timestamps are occurrence-indexed per path, not value-versioned:
  // both runtimes emit a fresh `new Date()`/`Utc::now()` per field, so
  // cross-field equality is incidental and millisecond collisions are
  // timing noise. Counting occurrences (not distinct values) keeps the
  // real semantics — the nth timestamp emission at a path must carry
  // the nth label — immune to clock granularity.
  const tsCount = new Map<string, number>();
  const mapSub = (id: string): string => {
    let v = subMap.get(id);
    if (v === undefined) {
      v = `sub-<${subMap.size + 1}>`;
      subMap.set(id, v);
    }
    return v;
  };
  const tsLabel = (path: string, _value: string): string => {
    const n = (tsCount.get(path) ?? 0) + 1;
    tsCount.set(path, n);
    return `<ts:${path}#${n}>`;
  };
  const normString = (s: string, path: string): string => {
    let out = scrubString(s);
    out = out.replace(SUB_ID_RE, (m) => mapSub(m));
    out = out.replace(ISO_TS, (m) => tsLabel(path, m));
    return out;
  };
  const norm = (value: unknown, path = ""): unknown => {
    if (typeof value === "string") {
      const key = path === "" ? "" : path.slice(path.lastIndexOf(".") + 1);
      if (key === "kind" && /^[A-Z][A-Z0-9_]*$/.test(value)) {
        return "<transport>";
      }
      return normString(value, path);
    }
    if (Array.isArray(value)) return value.map((v) => norm(v, path));
    if (value !== null && typeof value === "object") {
      const src = value as Record<string, unknown>;
      const keys = Object.keys(src).sort();
      const out: Record<string, unknown> = {};
      for (const k of keys) {
        // Additive capability fields (`build` provenance ADR-0037,
        // `command_metadata` #263) postdate the pinned TS snapshot;
        // covered by dedicated contract tests.
        if (k === "build" || k === "command_metadata") continue;
        out[scrubString(k)] = norm(src[k], path === "" ? k : `${path}.${k}`);
      }
      return out;
    }
    return value;
  };
  return norm as SideNormalizer;
}

function parseJsonOrText(stdout: string): unknown {
  try {
    return JSON.parse(stdout);
  } catch {
    return stdout;
  }
}

function normalizeStdout(norm: SideNormalizer, stdout: string): unknown {
  return norm(parseJsonOrText(stdout));
}

function normalizeStderr(norm: SideNormalizer, stderr: string): unknown {
  const trimmed = stderr.trim();
  if (trimmed === "") return "";
  try {
    return norm(JSON.parse(trimmed));
  } catch {
    return trimmed.split("\n").map((line) => {
      const t = line.trim();
      if (t === "") return "";
      try {
        return norm(JSON.parse(t));
      } catch {
        return (norm as (v: unknown) => unknown)(t);
      }
    });
  }
}

function normalizeCalls(norm: SideNormalizer, calls: FakeCall[]): unknown {
  return norm(calls.map((c) => ({ method: c.method, params: c.params })));
}

// --- MCP stdio session runner ----------------------------------------------

interface ProcResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

async function runProc(
  cmd: string[],
  env: Record<string, string>,
  cwd: string | undefined,
  stdin?: string,
): Promise<ProcResult> {
  const proc = Bun.spawn(cmd, {
    env,
    ...(cwd === undefined ? {} : { cwd }),
    stdout: "pipe",
    stderr: "pipe",
    stdin: stdin === undefined ? "ignore" : new Blob([stdin]),
  });
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

/**
 * Interactive newline-delimited JSON-RPC session against `serve`.
 * Requests are issued sequentially; every stdout line is recorded so
 * notifications/stray writes are compared too.
 */
class McpSession {
  private proc: Bun.PipedSubprocess;
  private buffer = "";
  private lines: string[] = [];
  private waiters = new Map<string, (line: string) => void>();
  private exited: Promise<number>;
  private nextId = 0;
  readonly transcript: Array<{ sent: string; response: string | null }> = [];

  constructor(cmd: string[], env: Record<string, string>, cwd: string) {
    const proc = Bun.spawn(cmd, {
      env,
      cwd,
      stdout: "pipe",
      stderr: "pipe",
      stdin: "pipe",
    });
    this.proc = proc;
    this.exited = proc.exited;
    void (async () => {
      const reader = proc.stdout.getReader();
      const decoder = new TextDecoder();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        this.buffer += decoder.decode(value, { stream: true });
        let newline = this.buffer.indexOf("\n");
        while (newline !== -1) {
          const line = this.buffer.slice(0, newline);
          this.buffer = this.buffer.slice(newline + 1);
          newline = this.buffer.indexOf("\n");
          if (line.trim() === "") continue;
          this.lines.push(line);
          let parsed: { id?: unknown };
          try {
            parsed = JSON.parse(line) as { id?: unknown };
          } catch {
            continue;
          }
          if (typeof parsed.id === "string" || typeof parsed.id === "number") {
            const waiter = this.waiters.get(String(parsed.id));
            if (waiter) {
              this.waiters.delete(String(parsed.id));
              waiter(line);
            }
          }
        }
      }
    })();
  }

  private send(line: string): void {
    this.proc.stdin.write(line + "\n");
    this.proc.stdin.flush();
  }

  /** JSON-RPC request; resolves with the raw response line. */
  async request(method: string, params?: unknown, timeoutMs = 15_000): Promise<string> {
    const id = `r${++this.nextId}`;
    const msg: Record<string, unknown> = { jsonrpc: "2.0", id, method };
    if (params !== undefined) msg.params = params;
    const sent = JSON.stringify(msg);
    const response = await new Promise<string>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`timeout waiting for ${method}`)), timeoutMs);
      this.waiters.set(id, (line) => {
        clearTimeout(timer);
        resolve(line);
      });
      this.send(sent);
    });
    this.transcript.push({ sent, response });
    return response;
  }

  /** Raw line (malformed JSON, invalid request shapes). */
  raw(line: string): void {
    this.send(line);
  }

  /** Notification: no id, must produce no response. */
  notify(method: string, params?: unknown): void {
    const msg: Record<string, unknown> = { jsonrpc: "2.0", method };
    if (params !== undefined) msg.params = params;
    this.send(JSON.stringify(msg));
  }

  /** Lines received so far that are not tied to a pending request. */
  unsolicited(): string[] {
    return this.lines;
  }

  async close(): Promise<ProcResult> {
    try {
      this.proc.stdin.end();
    } catch {
      /* already closed */
    }
    const status = await Promise.race([
      this.exited,
      new Promise<number>((resolve) => setTimeout(() => resolve(-1), 10_000)),
    ]);
    if (status === -1) this.proc.kill();
    const stderr = await new Response(this.proc.stderr).text();
    return { status: status === -1 ? null : status, stdout: this.lines.join("\n"), stderr };
  }
}

// --- scenarios ---------------------------------------------------------------

interface CliStep {
  kind: "cli";
  argv: string[];
  env?: Record<string, string>;
  envUnset?: string[];
}

interface ServeScript {
  kind: "serve";
  argv: string[];
  /** Sequential ops; `call` is one JSON-RPC request. */
  ops: Array<
    | { op: "request"; method: string; params?: unknown; timeoutMs?: number }
    | { op: "notify"; method: string; params?: unknown }
    | { op: "raw"; line: string }
    | { op: "push"; event: string; data: unknown }
    | { op: "dropSubs" }
    | { op: "subError"; code: string; message: string }
    | { op: "waitSubs"; count: number; timeoutMs?: number }
    | { op: "sleep"; ms: number }
  >;
  env?: Record<string, string>;
  envUnset?: string[];
}

interface TuiStep {
  kind: "tui";
  argv: string[];
  env?: Record<string, string>;
  envUnset?: string[];
}

type Step = CliStep | ServeScript | TuiStep;

interface Scenario {
  name: string;
  steps: Step[];
}

// --- per-side environment -----------------------------------------------------

interface SideDirs {
  stateDir: string;
  plugroot: string;
  xdgDir: string;
  homeDir: string;
  sockDir: string;
  herdrCliDir: string;
  cwd: string;
}

const fakes: FakeHerdr[] = [];
const tsSide = (() => {
  const dir = mkdtempSync(path.join(tmpdir(), "mcp-diff-ts-"));
  return {
    stateDir: path.join(dir, "state"),
    plugroot: "", // filled below
    xdgDir: path.join(dir, "xdg"),
    homeDir: path.join(dir, "home"),
    sockDir: path.join(dir, "sock"),
    herdrCliDir: path.join(dir, "bin"),
    cwd: path.join(dir, "cwd"),
  };
})();
const rsSide = (() => {
  const dir = mkdtempSync(path.join(tmpdir(), "mcp-diff-rs-"));
  return {
    stateDir: path.join(dir, "state"),
    plugroot: "",
    xdgDir: path.join(dir, "xdg"),
    homeDir: path.join(dir, "home"),
    sockDir: path.join(dir, "sock"),
    herdrCliDir: path.join(dir, "bin"),
    cwd: path.join(dir, "cwd"),
  };
})();
tsSide.plugroot = path.join(tsRoot, "plugins", "mcp");
rsSide.plugroot = makePlugRoot(path.join(work, "rs-side"));

let tsFake: FakeHerdr;
let rsFake: FakeHerdr;
const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();
let missingSock = "";

function sideEnv(dirs: SideDirs, fake: FakeHerdr, plugroot: string): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    HERDR_BIN_PATH: writeFakeHerdrCli(dirs.herdrCliDir),
    HERDR_PLUGIN_ROOT: plugroot,
    XDG_CONFIG_HOME: dirs.xdgDir,
    XDG_STATE_HOME: path.join(dirs.xdgDir, "state"),
    HOME: dirs.homeDir,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
  });
}

function resolvePlaceholders(value: string, fake: FakeHerdr, dirs: SideDirs): string {
  return value
    .replaceAll("{sock}", fake.socketPath)
    .replaceAll("{missingSock}", missingSock)
    .replaceAll("{cwd}", dirs.cwd);
}

function resolveEnv(
  env: Record<string, string> | undefined,
  fake: FakeHerdr,
  dirs: SideDirs,
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(env ?? {})) {
    out[k] = resolvePlaceholders(v, fake, dirs);
  }
  return out;
}

function resolveArgv(argv: string[], fake: FakeHerdr, dirs: SideDirs): string[] {
  return argv.map((a) => resolvePlaceholders(a, fake, dirs));
}

// --- step execution ------------------------------------------------------------

let failures = 0;
let comparisons = 0;

interface SideOutput {
  status: number | null;
  stdout: unknown;
  stderr: unknown;
  calls: unknown;
  transcript?: unknown;
}

async function runCliSide(
  cmd: string[],
  script: string | undefined,
  cwd: string,
  env: Record<string, string>,
  stdin: string | undefined,
): Promise<ProcResult> {
  if (script !== undefined) {
    return runProc(["bun", script, ...cmd], env, cwd, stdin);
  }
  return runProc(cmd, env, cwd, stdin);
}

async function runServeSide(
  spawnCmd: string[],
  script: string | undefined,
  cwd: string,
  env: Record<string, string>,
  step: ServeScript,
  fake: FakeHerdr,
): Promise<{ result: ProcResult; transcript: unknown }> {
  const fullCmd = script !== undefined ? ["bun", script, ...spawnCmd] : spawnCmd;
  const session = new McpSession(fullCmd, env, cwd);
  const transcript: Array<Record<string, unknown>> = [];
  let returnValue: { result: ProcResult; transcript: unknown } | undefined;
  // Successful events_subscribe responses yield per-side random
  // subscription ids; ops reference them as "{sub}" (latest) or
  // "{sub<N>}" (Nth successful subscribe, 1-based).
  const subIds: string[] = [];
  const resolveSubs = (value: unknown): unknown => {
    if (typeof value === "string") {
      const m = /^\{sub(\d*)\}$/.exec(value);
      if (m === null) return value;
      if (m[1] === "") return subIds[subIds.length - 1] ?? value;
      return subIds[Number(m[1]) - 1] ?? value;
    }
    if (Array.isArray(value)) return value.map(resolveSubs);
    if (value !== null && typeof value === "object") {
      const out: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
        out[k] = resolveSubs(v);
      }
      return out;
    }
    return value;
  };
  const harvestSubId = (responseLine: string, method: string, params: unknown): void => {
    if (method !== "tools/call") return;
    const p = params as { name?: string } | undefined;
    if (p?.name !== "events_subscribe") return;
    try {
      const doc = JSON.parse(responseLine) as {
        result?: { structuredContent?: { isError?: boolean; result?: { id?: unknown } } };
      };
      const sc = doc.result?.structuredContent;
      if (sc && sc.isError !== true && typeof sc.result?.id === "string") {
        subIds.push(sc.result.id);
      }
    } catch {
      /* non-JSON response line */
    }
  };
  try {
    for (const op of step.ops) {
      switch (op.op) {
        case "request": {
          const resolvedParams = resolveSubs(op.params);
          const sent = await session.request(op.method, resolvedParams, op.timeoutMs ?? 15_000);
          transcript.push({
            op: "request",
            method: op.method,
            params: resolvedParams ?? null,
            response: sent,
          });
          harvestSubId(sent, op.method, resolvedParams);
          break;
        }
        case "notify": {
          session.notify(op.method, op.params);
          transcript.push({ op: "notify", method: op.method, params: op.params ?? null });
          break;
        }
        case "raw": {
          session.raw(op.line);
          transcript.push({ op: "raw", line: op.line });
          break;
        }
        case "push": {
          fake.push(op.event, op.data);
          transcript.push({ op: "push", event: op.event });
          break;
        }
        case "dropSubs": {
          fake.dropAll();
          transcript.push({ op: "dropSubs" });
          break;
        }
        case "subError": {
          fake.sendSubscriptionError(op.code, op.message);
          transcript.push({ op: "subError", code: op.code });
          break;
        }
        case "waitSubs": {
          const deadline = Date.now() + (op.timeoutMs ?? 8_000);
          while (fake.subs.length < op.count && Date.now() < deadline) {
            await new Promise((r) => setTimeout(r, 50));
          }
          transcript.push({ op: "waitSubs", count: fake.subs.length });
          break;
        }
        case "sleep": {
          await new Promise((r) => setTimeout(r, op.ms));
          transcript.push({ op: "sleep", ms: op.ms });
          break;
        }
      }
    }
    // Give the server a beat to flush any trailing writes, then drain
    // remaining unsolicited lines via a final ping.
    await session.request("ping", undefined, 5_000).catch(() => "{}");
  } finally {
    const result = await session.close();
    // Merge transcript responses already recorded; append raw stdout
    // lines not tied to requests for stray-write comparison.
    returnValue = { result, transcript };
  }
  if (returnValue === undefined) {
    throw new Error("unreachable: serve session produced no result");
  }
  return returnValue;
}

function compareOutputs(label: string, ts: SideOutput, rs: SideOutput): void {
  comparisons += 1;
  if (onlyFilter !== undefined && !label.includes(onlyFilter)) {
    comparisons -= 1;
    return;
  }
  const tsJson = JSON.stringify(
    {
      status: ts.status,
      stdout: ts.stdout,
      stderr: ts.stderr,
      calls: ts.calls,
      transcript: ts.transcript ?? null,
    },
    null,
    2,
  );
  const rsJson = JSON.stringify(
    {
      status: rs.status,
      stdout: rs.stdout,
      stderr: rs.stderr,
      calls: rs.calls,
      transcript: rs.transcript ?? null,
    },
    null,
    2,
  );
  if (tsJson !== rsJson) {
    failures += 1;
    console.log(`DIFF ${label}`);
    const tsLines = tsJson.split("\n");
    const rsLines = rsJson.split("\n");
    const max = Math.max(tsLines.length, rsLines.length);
    let shown = 0;
    const cap = onlyFilter !== undefined ? 400 : 30;
    for (let li = 0; li < max && shown < cap; li += 1) {
      if (tsLines[li] !== rsLines[li]) {
        console.log(`  ts| ${tsLines[li] ?? ""}`);
        console.log(`  rs| ${rsLines[li] ?? ""}`);
        shown += 1;
      }
    }
    if (shown === cap) console.log("  … (truncated)");
  }
}

async function runStep(scName: string, index: number, step: Step): Promise<void> {
  const label = `${scName}#${index + 1} ${step.kind === "cli" ? step.argv.join(" ") : step.kind === "serve" ? `serve ${step.argv.join(" ")}` : `tui ${step.argv.join(" ")}`}`;
  if (onlyFilter !== undefined && !label.includes(onlyFilter)) return;

  const tsCallsBefore = tsFake.calls.length;
  const rsCallsBefore = rsFake.calls.length;

  let tsOut: SideOutput;
  let rsOut: SideOutput;

  if (step.kind === "serve") {
    const [tsR, rsR] = await Promise.all([
      runServeSide(
        ["serve", ...resolveArgv(step.argv, tsFake, tsSide)],
        tsCli,
        tsSide.cwd,
        { ...sideEnv(tsSide, tsFake, tsSide.plugroot), ...resolveEnv(step.env, tsFake, tsSide) },
        { ...step, argv: [] },
        tsFake,
      ),
      runServeSide(
        [rustBin, "serve", ...resolveArgv(step.argv, rsFake, rsSide)],
        undefined,
        rsSide.cwd,
        { ...sideEnv(rsSide, rsFake, rsSide.plugroot), ...resolveEnv(step.env, rsFake, rsSide) },
        { ...step, argv: [] },
        rsFake,
      ),
    ]);
    tsOut = {
      status: tsR.result.status,
      stdout: tsNorm(tsR.result.stdout),
      stderr: tsNorm(tsR.result.stderr),
      calls: tsNorm(tsFake.calls.slice(tsCallsBefore)),
      transcript: tsNorm(tsR.transcript),
    };
    rsOut = {
      status: rsR.result.status,
      stdout: rsNorm(rsR.result.stdout),
      stderr: rsNorm(rsR.result.stderr),
      calls: rsNorm(rsFake.calls.slice(rsCallsBefore)),
      transcript: rsNorm(rsR.transcript),
    };
  } else {
    const isTui = step.kind === "tui";
    const tsScript = isTui ? tsTui : tsCli;
    const tsArgv = resolveArgv(step.argv, tsFake, tsSide);
    const rsArgv = resolveArgv(step.argv, rsFake, rsSide);
    const [ts, rs] = await Promise.all([
      runCliSide(
        tsArgv,
        tsScript,
        tsSide.cwd,
        { ...sideEnv(tsSide, tsFake, tsSide.plugroot), ...resolveEnv(step.env, tsFake, tsSide) },
        undefined,
      ),
      runCliSide(
        [rustBin, ...(isTui ? ["tui", ...rsArgv] : rsArgv)],
        undefined,
        rsSide.cwd,
        { ...sideEnv(rsSide, rsFake, rsSide.plugroot), ...resolveEnv(step.env, rsFake, rsSide) },
        undefined,
      ),
    ]);
    tsOut = {
      status: ts.status,
      stdout: tsNorm(parseJsonOrText(ts.stdout)),
      stderr: tsNorm(parseJsonOrText(ts.stderr)),
      calls: tsNorm(tsFake.calls.slice(tsCallsBefore)),
    };
    rsOut = {
      status: rs.status,
      stdout: rsNorm(parseJsonOrText(rs.stdout)),
      stderr: rsNorm(parseJsonOrText(rs.stderr)),
      calls: rsNorm(rsFake.calls.slice(rsCallsBefore)),
    };
  }

  compareOutputs(label, tsOut, rsOut);
}

// --- scenarios -----------------------------------------------------------------

const SCENARIOS: Scenario[] = [
  {
    name: "meta",
    steps: [
      { kind: "cli", argv: ["capability"] },
      { kind: "cli", argv: ["capability", "--access-level", "supervised"] },
      { kind: "cli", argv: ["capability", "--access-level", "full"] },
      { kind: "cli", argv: ["capability", "--socket", "{sock}"] },
      { kind: "cli", argv: ["capability", "--socket", "{missingSock}"] },
      { kind: "cli", argv: ["capability", "--session", "ghost-session"] },
      { kind: "cli", argv: ["capability", "--access-level", "bogus"] },
      { kind: "cli", argv: ["capability", "--bogus-flag"] },
      { kind: "cli", argv: ["help"] },
      { kind: "cli", argv: ["--help"] },
      { kind: "cli", argv: ["-h"] },
      { kind: "cli", argv: [] },
      { kind: "cli", argv: ["bogus-command"] },
      // Plugin-override failure surfaces in the availability report.
      {
        kind: "cli",
        argv: ["capability"],
        env: { HERDR_MCP_ROOT_GIT: "/nonexistent/mcp-fixture-root" },
      },
      // Missing-socket capability: unreachable session probe.
      {
        kind: "cli",
        argv: ["capability", "--socket", "{missingSock}"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
    ],
  },
  {
    name: "serve-readonly",
    steps: [
      {
        kind: "serve",
        argv: [],
        ops: [
          {
            op: "request",
            method: "initialize",
            params: {
              protocolVersion: "2025-06-18",
              capabilities: {},
              clientInfo: { name: "diff", version: "0" },
            },
          },
          { op: "notify", method: "notifications/initialized" },
          { op: "request", method: "initialize", params: { protocolVersion: "1999-01-01" } },
          { op: "request", method: "ping" },
          { op: "request", method: "tools/list" },
          { op: "request", method: "resources/list" },
          { op: "request", method: "resources/read", params: { uri: "whatever" } },
          { op: "request", method: "bogus/method" },
          { op: "raw", line: "this is not json" },
          { op: "raw", line: "[1,2,3]" },
          { op: "raw", line: '{"jsonrpc":"2.0","method":"ping"}' },
          { op: "request", method: "tools/call", params: {} },
          { op: "request", method: "tools/call", params: { name: "" } },
          { op: "request", method: "tools/call", params: { name: 42 } },
          { op: "request", method: "tools/call", params: { name: "no_such_tool" } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "herdr_capability", arguments: "not-an-object" },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "herdr_capability", arguments: [1] },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "herdr_capability", arguments: null },
          },
          { op: "request", method: "tools/call", params: { name: "herdr_capability" } },
          { op: "request", method: "tools/call", params: { name: "session_snapshot" } },
          { op: "request", method: "tools/call", params: { name: "agent_list" } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_get", arguments: { target: "pane-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_get",
              arguments: {
                target: "pane-1",
                expect_state_seq: 7,
                expect_agent_session: "sess-fixture-1",
                expect_pane: "pane-1",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_get", arguments: { target: "pane-1", expect_state_seq: 8 } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_get",
              arguments: { target: "pane-1", expect_agent_session: "other" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_get", arguments: { target: "pane-1", expect_pane: "pane-9" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_get", arguments: { target: "ghost" } },
          },
          { op: "request", method: "tools/call", params: { name: "agent_get" } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_read", arguments: { target: "pane-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_read",
              arguments: { target: "pane-1", source: "recent", format: "text" },
            },
          },
          { op: "request", method: "tools/call", params: { name: "agent_read" } },
          { op: "request", method: "tools/call", params: { name: "workspace_list" } },
          { op: "request", method: "tools/call", params: { name: "pane_list" } },
          // Sibling-plugin read tools (fixture argv echo).
          {
            op: "request",
            method: "tools/call",
            params: { name: "conversations_search", arguments: {} },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "conversations_search",
              arguments: {
                pane: "pane-1",
                session_id: "sess-fixture-1",
                provider: "claude",
                type: "user",
                limit: 5,
                cursor: "cur-1",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "conversations_show", arguments: { ref: "sess-fixture-1" } },
          },
          { op: "request", method: "tools/call", params: { name: "conversations_show" } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "git_status", arguments: { pane_id: "pane-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "git_status", arguments: { pane_id: "ghost" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "git_files", arguments: { pane_id: "pane-1", path: ["src", "docs"] } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "git_log",
              arguments: {
                pane_id: "pane-1",
                limit: 10,
                skip: 2,
                all: true,
                first_parent: true,
                author: "me",
                grep: "fix",
                since: "2026-01-01",
                until: "2026-02-01",
                path: ["a.rs"],
              },
            },
          },
          { op: "request", method: "tools/call", params: { name: "projects_list", arguments: {} } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "projects_list", arguments: { all: true } },
          },
          { op: "request", method: "tools/call", params: { name: "usage_report", arguments: {} } },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "usage_report",
              arguments: {
                from: "2026-01-01",
                to: "2026-02-01",
                pane: "pane-1",
                session_id: "s",
                provider: "claude",
              },
            },
          },
          // Read-only mutation gate.
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { target: "pane-1", text: "hi" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_interrupt", arguments: { target: "pane-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_start", arguments: { pane_id: "pane-3", agent: "claude" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "workspace_create", arguments: { cwd: "/tmp/x" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "handoff_invoke", arguments: { operation: "execute", id: "ho-1" } },
          },
          // agent_wait is read-only (blocking observation).
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_wait", arguments: { target: "pane-1" } },
            timeoutMs: 20_000,
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_wait",
              arguments: { target: "pane-1", until: ["idle", "done"], timeout_ms: 5000 },
            },
            timeoutMs: 20_000,
          },
        ],
      },
      // Plugin failure modes at read-only (controls fixture fails).
      {
        kind: "serve",
        argv: [],
        env: { HERDR_FIXTURE_FAIL: "controls" },
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_wait", arguments: { target: "pane-1" } },
            timeoutMs: 20_000,
          },
        ],
      },
      {
        kind: "serve",
        argv: [],
        env: { HERDR_FIXTURE_FAIL_JSON: "git" },
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "git_status", arguments: { pane_id: "pane-1" } },
          },
        ],
      },
      // Unreachable socket: every tool surfaces session_unreachable-ish errors.
      {
        kind: "serve",
        argv: ["--socket", "{missingSock}"],
        ops: [
          { op: "request", method: "initialize", params: {} },
          { op: "request", method: "tools/call", params: { name: "session_snapshot" } },
          { op: "request", method: "tools/call", params: { name: "herdr_capability" } },
        ],
      },
    ],
  },
  {
    name: "serve-supervised",
    steps: [
      {
        kind: "serve",
        argv: ["--access-level", "supervised"],
        ops: [
          { op: "request", method: "initialize", params: {} },
          { op: "request", method: "tools/list" },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { target: "pane-1", text: "do the thing" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { target: "pane-1", text: "--flag-like" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_prompt",
              arguments: {
                target: "pane-1",
                text: "wait for it",
                wait: true,
                wait_until: ["idle"],
                timeout_ms: 3000,
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_prompt",
              arguments: {
                target: "pane-1",
                text: "guarded",
                expect_state_seq: 7,
                expect_agent_session: "sess-fixture-1",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_prompt",
              arguments: { target: "pane-1", text: "stale", expect_state_seq: 99 },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { text: "no target" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_wait",
              arguments: { target: "pane-2", until: ["done"], timeout_ms: 100 },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_interrupt", arguments: { target: "pane-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_interrupt",
              arguments: { target: "pane-1", keys: ["ctrl-c", "enter"] },
            },
          },
          // agent_start permission-mode cap: supervised caps at supervised.
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_start", arguments: { pane_id: "pane-3", agent: "claude" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: { pane_id: "pane-3", agent: "claude", permission_mode: "supervised" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: { pane_id: "pane-3", agent: "claude", permission_mode: "full-access" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: { pane_id: "pane-3", agent: "claude", permission_mode: "bogus" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: {
                pane_id: "pane-3",
                agent: "claude",
                name: "bot",
                model: "opus",
                reasoning: "high",
                resume: "sess-x",
                resume_from: "pane-9",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: {
                pane_id: "pane-3",
                agent: "claude",
                extra_args: ["--verbose"],
                wait: true,
                wait_until: ["idle"],
                wait_timeout_ms: 5000,
                timeout_ms: 10000,
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_start", arguments: { pane_id: "ghost", agent: "claude" } },
          },
          // workspace_create via herdr RPC.
          {
            op: "request",
            method: "tools/call",
            params: { name: "workspace_create", arguments: {} },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "workspace_create",
              arguments: { cwd: "/tmp/ws", label: "lbl", focus: true },
            },
          },
          // handoff_invoke flag mapping.
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "handoff_invoke",
              arguments: {
                operation: "execute",
                id: "ho-seed-1",
                dry_run: true,
                target_pane: "pane-5",
                worktree: true,
                worktree_branch: "b",
                wait_ms: 1000,
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "handoff_invoke",
              arguments: {
                operation: "delegate",
                id: "ho-seed-1",
                task: "t",
                note: "n",
                requirement: ["r1", "r2"],
                conversation: ["c"],
                checkpoint: ["cp"],
                external: ["e"],
                handoff: ["h"],
                no_execute: true,
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "handoff_invoke",
              arguments: { operation: "merge-back", id: "ho-seed-1", task: "t", dry_run: true },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "handoff_invoke", arguments: { operation: "bogus", id: "ho-1" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "handoff_invoke",
              arguments: { operation: "execute", id: "ho-1", bogus_flag: true },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "handoff_invoke",
              arguments: { operation: "delegate", id: "ho-1", worktree_branch: "x" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "handoff_invoke", arguments: { operation: "execute" } },
          },
        ],
      },
      // full access passes permission_mode through.
      {
        kind: "serve",
        argv: ["--access-level", "full"],
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: { pane_id: "pane-3", agent: "claude", permission_mode: "full-access" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "agent_start",
              arguments: { pane_id: "pane-3", agent: "claude", permission_mode: "auto" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_start", arguments: { pane_id: "pane-3", agent: "claude" } },
          },
        ],
      },
      // Fixture failure mapping under supervised.
      {
        kind: "serve",
        argv: ["--access-level", "supervised"],
        env: { HERDR_FIXTURE_FAIL: "controls" },
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { target: "pane-1", text: "hi" } },
          },
        ],
      },
      {
        kind: "serve",
        argv: ["--access-level", "supervised"],
        env: { HERDR_FIXTURE_FAIL_JSON: "handoff" },
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "handoff_invoke", arguments: { operation: "execute", id: "ho-1" } },
          },
        ],
      },
      // Plugin unavailable: bogus override for controls.
      {
        kind: "serve",
        argv: ["--access-level", "supervised"],
        env: { HERDR_MCP_ROOT_CONTROLS: "/nonexistent/mcp-fixture-root" },
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "agent_prompt", arguments: { target: "pane-1", text: "hi" } },
          },
        ],
      },
    ],
  },
  {
    name: "serve-events",
    steps: [
      {
        kind: "serve",
        argv: [],
        ops: [
          { op: "request", method: "initialize", params: {} },
          // Default subscribe: pane.agent_status_changed across panes.
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_subscribe", arguments: {} },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}" } },
          },
          {
            op: "push",
            event: "pane.agent_status_changed",
            data: { pane_id: "pane-1", agent_status: "working", state_change_seq: 8 },
          },
          { op: "sleep", ms: 200 },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}" } },
          },
          // wait with pushed event.
          {
            op: "push",
            event: "pane.agent_status_changed",
            data: { pane_id: "pane-2", agent_status: "idle", state_change_seq: 10 },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_wait",
              arguments: { subscription_id: "{sub}", timeout_ms: 3000 },
            },
            timeoutMs: 10_000,
          },
          // wait timeout → timed_out.
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_wait",
              arguments: { subscription_id: "{sub}", timeout_ms: 60 },
            },
            timeoutMs: 10_000,
          },
          // cursor semantics.
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}", cursor: 1 } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_unsubscribe", arguments: { subscription_id: "{sub}" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}" } },
          },
          // Second subscription: type filters + pane/workspace filters.
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_subscribe",
              arguments: {
                types: ["pane.agent_status_changed", "pane.created"],
                pane_id: "pane-1",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_subscribe",
              arguments: {
                types: ["agent.status_changed"],
                workspace_id: "ws-2",
                agent_status: "idle",
                agent: "claude",
              },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_subscribe",
              arguments: {
                types: ["pane.output_matched"],
                pane_id: "pane-1",
                match: { type: "regex", value: "ERROR" },
                source: "recent",
                lines: 50,
                strip_ansi: true,
              },
            },
          },
          // Invalid subscribe args.
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_subscribe", arguments: { types: ["bogus.type"] } },
          },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_subscribe", arguments: { types: ["pane.output_matched"] } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_subscribe",
              arguments: { types: ["pane.agent_status_changed"], pane_id: "ghost" },
            },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_subscribe",
              arguments: { types: ["pane.agent_status_changed"], workspace_id: "ghost-ws" },
            },
          },
          { op: "request", method: "tools/call", params: { name: "events_poll" } },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_unsubscribe", arguments: { subscription_id: "sub-9-zzzzzz" } },
          },
        ],
      },
      // Socket drop → gap/resync notices on the next poll.
      {
        kind: "serve",
        argv: [],
        ops: [
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_subscribe", arguments: {} },
          },
          { op: "dropSubs" },
          { op: "waitSubs", count: 2, timeoutMs: 10_000 },
          { op: "sleep", ms: 300 },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}" } },
          },
          // events_lost error frame → terminal error surfaces on poll/wait.
          { op: "subError", code: "events_lost", message: "upstream lost events" },
          { op: "sleep", ms: 300 },
          {
            op: "request",
            method: "tools/call",
            params: { name: "events_poll", arguments: { subscription_id: "{sub}" } },
          },
          {
            op: "request",
            method: "tools/call",
            params: {
              name: "events_wait",
              arguments: { subscription_id: "{sub}", timeout_ms: 100 },
            },
            timeoutMs: 10_000,
          },
        ],
      },
    ],
  },
  {
    name: "tui",
    steps: [
      { kind: "tui", argv: ["help"] },
      { kind: "tui", argv: ["--help"] },
      { kind: "tui", argv: ["bogus"] },
      // Non-TTY stdin → plain-text capability summary.
      { kind: "tui", argv: ["main"] },
      { kind: "tui", argv: [] },
      // open action → plugin.pane.open with pinned env.
      {
        kind: "tui",
        argv: ["open"],
        env: {
          HERDR_TUI_WORKSPACE_ID: "ws-1",
          HERDR_TUI_TAB_ID: "tab-1",
          HERDR_TUI_PANE_ID: "pane-1",
          HERDR_TUI_CWD: "/fixture/cwd",
        },
      },
      // open with HERDR_PLUGIN_CONTEXT_JSON origin fields.
      {
        kind: "tui",
        argv: ["open"],
        env: {
          HERDR_PLUGIN_CONTEXT_JSON: JSON.stringify({
            workspace_id: "ws-2",
            tab_id: "tab-2",
            focused_pane_id: "pane-2",
            focused_pane: { pane_id: "pane-2", cwd: "/fixture/cwd2" },
          }),
        },
      },
      // open against unreachable socket → error envelope on stderr.
      { kind: "tui", argv: ["open"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
    ],
  },
];

// --- run -----------------------------------------------------------------------

try {
  tsFake = await makeFakeHerdr(tsSide.sockDir);
  rsFake = await makeFakeHerdr(rsSide.sockDir);
  fakes.push(tsFake, rsFake);
  missingSock = path.join(work, "missing", "herdr.sock");

  for (const d of [tsSide, rsSide]) {
    mkdirSync(d.stateDir, { recursive: true });
    mkdirSync(d.cwd, { recursive: true });
  }
  scrubPathsInit();

  for (const sc of SCENARIOS) {
    for (const [i, step] of sc.steps.entries()) {
      await runStep(sc.name, i, step);
    }
  }
} finally {
  await Promise.all(fakes.map((f) => f.close()));
  if (keepTmp) {
    console.log(`kept tmp dir: ${work}`);
  } else {
    rmSync(work, { recursive: true, force: true });
  }
}

console.log(`${comparisons - failures}/${comparisons} comparisons identical`);
if (failures > 0) {
  console.log(`${failures} diff(s) found`);
  process.exit(1);
}
