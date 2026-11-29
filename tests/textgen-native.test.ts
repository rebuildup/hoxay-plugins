import { afterAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { textgenBinary } from "./helpers/textgen-bin";
import { testEnv } from "./helpers/test-env";

/**
 * Contract tests for the NATIVE rebuildup.textgen plugin (Issue #331,
 * ADR-0035). The binary under test is resolved by {@link textgenBinary}:
 * committed `plugins/textgen/bin/textgen` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (textgen.test.ts,
 * textgen-cli.test.ts, textgen-t3.test.ts, textgen-tui.test.ts) at the
 * public-CLI boundary: capability/usage, generate over the agent-pane
 * path (workspace.create → agent.start → agent.prompt → agent.read →
 * workspace.close) and the opt-in API path, output-marker extraction
 * and validation, git-context via the sibling rebuildup.git fixture,
 * config subcommands, watch-next-prompt JSONL events, quota guard via
 * the sibling rebuildup.usage fixture, and the non-TTY `tui` fallback.
 * No real herdr session is touched; every socket call goes through the
 * fake, and API calls go to a loopback fixture server.
 */

const dirs: string[] = [];
const cleanups: (() => Promise<void> | void)[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "textgen-native-"));
  dirs.push(dir);
  return dir;
}

afterAll(async () => {
  for (const c of cleanups.splice(0)) await c();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

// --- fake herdr socket -------------------------------------------------------

interface FakeCall {
  method: string;
  params: Record<string, unknown>;
}

interface FakeState {
  manifests:
    | { agent: string; source?: string; source_kind?: string; warning?: string | null }[]
    | "error";
  agentReadText: string;
  promptAgentStatus: string;
  promptError: { code: string; message: string } | null;
  promptRaceFailures: number;
  startError: { code: string; message: string } | null;
  startBusyFailures: number;
  createError: { code: string; message: string } | null;
  readError: { code: string; message: string } | null;
  paneReadText: string;
  subscribeEvents: { event: string; data: Record<string, unknown> }[];
  subscribeError: { code: string; message: string } | null;
}

function defaultFakeState(): FakeState {
  return {
    manifests: [{ agent: "claude" }, { agent: "codex" }],
    agentReadText:
      "noise\n<<<TEXTGEN_RESULT>>>\nFixture generated text.\n<<<TEXTGEN_END>>>\ntrailing\n",
    promptAgentStatus: "idle",
    promptError: null,
    promptRaceFailures: 0,
    startError: null,
    startBusyFailures: 0,
    createError: null,
    readError: null,
    paneReadText: "fixture pane scrollback",
    subscribeEvents: [],
    subscribeError: null,
  };
}

interface FakeHerdr {
  socketPath: string;
  calls: FakeCall[];
  state: FakeState;
  close(): Promise<void>;
}

async function startFakeHerdr(): Promise<FakeHerdr> {
  const dir = tempDir();
  const socketPath = path.join(dir, "herdr.sock");
  const calls: FakeCall[] = [];
  const state = defaultFakeState();
  const { createServer } = await import("node:net");

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "server.agent_manifests":
        if (state.manifests === "error") {
          return { error: { code: "manifests_failed", message: "fixture" } };
        }
        return { result: { manifests: state.manifests } };
      case "session.snapshot":
        return {
          result: {
            snapshot: {
              session: { name: "test" },
              panes: [{ pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1" }],
              agents: {
                "pane-1": {
                  pane_id: "pane-1",
                  workspace_id: "ws-1",
                  tab_id: "tab-1",
                  agent: "claude",
                  agent_status: "working",
                  state_change_seq: 7,
                  agent_session: null,
                  interactive_ready: true,
                  launch_pending: false,
                },
              },
            },
          },
        };
      case "workspace.create":
        if (state.createError) return { error: state.createError };
        return {
          result: {
            type: "workspace_created",
            workspace: { workspace_id: "ws-tg-1" },
            tab: { tab_id: "tab-tg-1", workspace_id: "ws-tg-1" },
            root_pane: { pane_id: "pane-tg-1", workspace_id: "ws-tg-1" },
          },
        };
      case "agent.start":
        if (state.startBusyFailures > 0) {
          state.startBusyFailures -= 1;
          return {
            error: {
              code: "agent_pane_busy",
              message: "agent_pane_busy: not an available shell",
            },
          };
        }
        if (state.startError) return { error: state.startError };
        return {
          result: {
            type: "agent_started",
            agent: {
              name: "tg-agent-fake",
              pane_id: "pane-tg-1",
              workspace_id: "ws-tg-1",
              agent: String(params.kind ?? "claude"),
              agent_status: "idle",
            },
            argv: params.args ?? [],
          },
        };
      case "agent.prompt":
        if (state.promptRaceFailures > 0) {
          state.promptRaceFailures -= 1;
          return {
            error: {
              code: "agent_not_ready",
              message: "not an active named agent",
            },
          };
        }
        if (state.promptError) return { error: state.promptError };
        return {
          result: {
            type: "agent_prompted",
            agent: { name: params.target, agent_status: state.promptAgentStatus },
          },
        };
      case "agent.read":
        if (state.readError) return { error: state.readError };
        return {
          result: {
            type: "agent_read",
            read: { text: state.agentReadText },
          },
        };
      case "workspace.close":
        return { result: { type: "workspace_closed" } };
      case "pane.read":
        return {
          result: { type: "pane_read", read: { text: state.paneReadText } },
        };
      case "pane.report_metadata":
        return { result: { type: "metadata_reported" } };
      case "plugin.pane.open":
        return {
          result: {
            type: "pane_opened",
            pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
          },
        };
      default:
        return {
          error: { code: "method_not_found", message: `unknown: ${method}` },
        };
    }
  };

  const server = createServer((conn) => {
    let buffer = "";
    let subscribeHandled = false;
    conn.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      let nl = buffer.indexOf("\n");
      while (nl !== -1) {
        const line = buffer.slice(0, nl);
        buffer = buffer.slice(nl + 1);
        nl = buffer.indexOf("\n");
        if (!line.trim()) continue;
        const message = JSON.parse(line) as {
          id?: string;
          method?: string;
          params?: Record<string, unknown>;
        };
        const params = message.params ?? {};
        calls.push({ method: message.method ?? "", params });

        // events.subscribe is long-lived: ack/error, then scripted
        // events, then close (stream end).
        if (message.method === "events.subscribe" && !subscribeHandled) {
          subscribeHandled = true;
          if (state.subscribeError) {
            conn.write(
              `${JSON.stringify({ id: message.id, error: state.subscribeError })}\n`,
            );
            continue;
          }
          conn.write(
            `${JSON.stringify({ id: message.id, result: { subscription: "sub-1" } })}\n`,
          );
          const events = state.subscribeEvents;
          setTimeout(() => {
            for (const ev of events) {
              conn.write(`${JSON.stringify({ event: ev.event, data: ev.data })}\n`);
            }
            setTimeout(() => conn.end(), 100);
          }, 20);
          continue;
        }

        const { result, error } = handle(message.method, params);
        conn.write(
          `${JSON.stringify(error ? { id: message.id, error } : { id: message.id, result })}\n`,
        );
      }
    });
  });
  await new Promise<void>((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(socketPath, () => resolveListen());
  });

  const fake: FakeHerdr = {
    socketPath,
    calls,
    state,
    close: () =>
      new Promise<void>((resolveClose) => server.close(() => resolveClose())),
  };
  cleanups.push(() => fake.close());
  return fake;
}

// --- fixture sibling plugins -------------------------------------------------

const GIT_FIXTURE = `#!/usr/bin/env bun
// Fixture rebuildup.git for the textgen parity harness. Answers the
// git-v1 commands gitcontext invokes; pane selects the scenario.
const args = process.argv.slice(2);
// Rebuild argv properly: flags consume the following value.
const argv = [];
for (let i = 0; i < args.length; i += 1) {
  const a = args[i];
  if (a === "--max-bytes" || a === "--limit" || a === "--session" || a === "--socket" || a === "--timeout") { i += 1; continue; }
  if (a.startsWith("--")) continue;
  argv.push(a);
}
const cmd = argv[0] ?? "";
// pane is argv[1] for repo commands, argv[2] for \`pr status <pane>\`.
const pane = cmd === "pr" ? (argv[2] ?? "pane-1") : (argv[1] ?? "pane-1");
const CONTRACT = "herdr-plugins.git/v1";
const out = (v) => process.stdout.write(JSON.stringify(v) + "\\n");
const fail = (kind, message) => {
  process.stderr.write(JSON.stringify({ error: { kind, message } }) + "\\n");
  process.exit(1);
};

if (pane === "pane-broken") fail("repo_missing", "no git repository for pane");
if (pane === "pane-badcontract") {
  out({ contract: "herdr-plugins.git/v9", repo: { root: "/x", bare: false } });
  process.exit(0);
}
if (pane === "pane-bare") {
  out({ contract: CONTRACT, repo: { root: "/x", bare: true }, branch: { name: "main" }, changes: {} });
  process.exit(0);
}

const REPO_ROOT = process.env.GIT_FIXTURE_REPO ?? "/fixture/repo";
const status = {
  contract: CONTRACT,
  repo: { root: REPO_ROOT, bare: false },
  branch: { name: pane === "pane-2" ? "pr-branch" : "feature/fixture" },
  changes: pane === "pane-empty"
    ? { staged: 0, unstaged: 0, untracked: 0, conflicted: 0 }
    : { staged: 2, unstaged: 1, untracked: 3, conflicted: 0 },
};
const statOut = " src/a.ts | 10 +++++-----\\n src/b.ts |  4 ++--\\n 2 files changed, 8 insertions(+), 6 deletions(-)\\n";
const patch = [
  "diff --git a/src/a.ts b/src/a.ts",
  "index 1111111..2222222 100644",
  "--- a/src/a.ts",
  "+++ b/src/a.ts",
  "@@ -1,3 +1,3 @@",
  " line one",
  "-old line",
  "+new line",
  " line three",
  "",
].join("\\n");

if (cmd === "status") { out(status); process.exit(0); }
if (cmd === "diff") {
  const staged = argv.includes("--staged");
  const stat = argv.includes("--stat");
  if (pane === "pane-empty" && staged) { out({ contract: CONTRACT, output: "", truncated: false }); process.exit(0); }
  if (stat) { out({ contract: CONTRACT, stat_output: statOut, truncated: false }); process.exit(0); }
  out({ contract: CONTRACT, output: patch, truncated: false });
  process.exit(0);
}
if (cmd === "compare") {
  if (pane === "pane-2") fail("no_upstream", "no compare base for branch");
  out({ contract: CONTRACT, patch, patch_truncated: false });
  process.exit(0);
}
if (cmd === "log") {
  out({
    contract: CONTRACT,
    commits: [
      { sha: "abcdef1234567890", subject: "feat: add fixture (#12)" },
      { sha: "0123456789abcdef", subject: "fix: repair thing" },
    ],
  });
  process.exit(0);
}
if (cmd === "pr" && argv[1] === "status") {
  if (pane === "pane-2" || pane === "pane-empty") {
    out({ contract: CONTRACT, pr: null });
  } else {
    out({
      contract: CONTRACT,
      pr: {
        number: 12,
        title: "Fixture PR",
        state: "OPEN",
        isDraft: false,
        url: "https://example.com/pr/12",
        headRefName: "feature/fixture",
        baseRefName: "main",
      },
    });
  }
  process.exit(0);
}
fail("usage", "fixture git: unrecognized argv " + args.join(" "));
`;

const USAGE_FIXTURE = `#!/usr/bin/env bun
const args = process.argv.slice(2);
const i = args.indexOf("--provider");
const kind = i === -1 ? "" : args[i + 1] ?? "";
const pct = kind === "codex" ? 10 : 80;
const status = kind === "gemini" ? "no_credential" : "ok";
process.stdout.write(JSON.stringify({
  contract: "herdr-plugins.usage/v1",
  providers: [{ provider: kind || "unknown", status, windows: status === "ok" ? [{ id: "w1", used_percent: pct }] : [] }],
}) + "\\n");
`;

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

/** One plugroot per test: <tmp>/plugroot/{textgen,git,usage}. */
function makePlugRoot(): { plugroot: string; env: Record<string, string> } {
  const dir = tempDir();
  const plugroot = path.join(dir, "plugroot");
  mkdirSync(path.join(plugroot, "textgen"), { recursive: true });
  writeFixturePlugin(plugroot, "git", "rebuildup.git", GIT_FIXTURE);
  writeFixturePlugin(plugroot, "usage", "rebuildup.usage", USAGE_FIXTURE);
  return {
    plugroot: path.join(plugroot, "textgen"),
    env: { HERDR_PLUGIN_ROOT: path.join(plugroot, "textgen") },
  };
}

// --- runner ------------------------------------------------------------------

interface CliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  lines: Record<string, unknown>[];
}

function parseOut(stdout: string, stderr: string, status: number): CliResult {
  let json: Record<string, unknown> | null = null;
  try {
    json = JSON.parse(stdout) as Record<string, unknown>;
  } catch {
    /* non-JSON stdout (JSONL, help text) */
  }
  const lines = stdout
    .split("\n")
    .filter((l) => l.trim() !== "")
    .map((l) => {
      try {
        return JSON.parse(l) as Record<string, unknown>;
      } catch {
        return null;
      }
    })
    .filter((v): v is Record<string, unknown> => v !== null);
  return { status, stdout, stderr, json, lines };
}

function runCli(
  args: string[],
  env: Record<string, string>,
  opts: { stdin?: string; cwd?: string } = {},
): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(textgenBinary(), args, {
      env: testEnv(env),
      cwd: opts.cwd,
      stdio: [opts.stdin === undefined ? "ignore" : "pipe", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (c: Buffer) => {
      stdout += c.toString("utf8");
    });
    child.stderr?.on("data", (c: Buffer) => {
      stderr += c.toString("utf8");
    });
    child.stdin?.on("error", () => {});
    if (opts.stdin !== undefined) child.stdin?.end(opts.stdin);
    child.on("error", reject);
    child.on("close", (code) => resolve(parseOut(stdout, stderr, code ?? -1)));
  });
}

interface Rig {
  fake: FakeHerdr;
  env: Record<string, string>;
  cwd: string;
}

async function rig(config: Record<string, unknown> = {}): Promise<Rig> {
  const fake = await startFakeHerdr();
  const plug = makePlugRoot();
  const dir = tempDir();
  const configDir = path.join(dir, "config");
  const stateDir = path.join(dir, "state");
  const gitRepo = path.join(dir, "gitrepo");
  mkdirSync(configDir, { recursive: true });
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(gitRepo, { recursive: true });
  writeFileSync(
    path.join(gitRepo, "AGENTS.md"),
    "# Fixture conventions\n\n- Use conventional commits.\n",
  );
  writeFileSync(
    path.join(configDir, "config.json"),
    `${JSON.stringify(config, null, 2)}\n`,
  );
  return {
    fake,
    cwd: dir,
    env: {
      HERDR_SOCKET_PATH: fake.socketPath,
      HERDR_PLUGIN_CONFIG_DIR: configDir,
      HERDR_PLUGIN_STATE_DIR: stateDir,
      GIT_FIXTURE_REPO: gitRepo,
      ...plug.env,
    },
  };
}

function writeInput(r: Rig, name: string, value: Record<string, unknown>): string {
  const file = path.join(r.cwd, name);
  writeFileSync(file, `${JSON.stringify(value)}\n`);
  return file;
}

// --- tests -------------------------------------------------------------------

describe("capability / usage", () => {
  test("capability reports contract, tasks, providers, git integration", async () => {
    const r = await rig();
    const res = await runCli(["capability"], r.env);
    expect(res.status).toBe(0);
    const cap = res.json;
    expect(cap?.contract).toBe("herdr-plugins.textgen/v1");
    expect(cap?.plugin).toBe("rebuildup.textgen");
    expect(cap?.version).toBe("0.8.0");
    const tasks = cap?.tasks as { kind: string; paths: string[] }[];
    expect(tasks.map((t) => t.kind)).toEqual([
      "thread_title",
      "branch_name",
      "commit_message",
      "pr_content",
      "review_guide",
      "next_prompt",
    ]);
    const review = tasks.find((t) => t.kind === "review_guide");
    expect(review?.paths).toEqual(["agent"]);
    const integrations = cap?.integrations as {
      git?: { status: string; plugin_id: string };
    };
    expect(integrations.git?.status).toBe("resolved");
    expect(integrations.git?.plugin_id).toBe("rebuildup.git");
    const providers = cap?.providers as { agent: { id: string }[]; api: unknown[] };
    expect(providers.agent.length).toBeGreaterThan(0);
    expect(providers.agent[0]?.id).toMatch(/^agent:/);
    expect(Array.isArray(cap?.mutation_commands)).toBe(true);
  });

  test("help and unknown commands fail as usage errors", async () => {
    const r = await rig();
    const help = await runCli(["help"], r.env);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("herdr-plugins.textgen/v1");
    expect(help.stdout).toContain("tasks: thread_title");
    const bogus = await runCli(["bogus"], r.env);
    expect(bogus.status).toBe(2);
    const err = JSON.parse(bogus.stderr) as { error: { code: string } };
    expect(err.error.code).toBe("usage");
  });
});

describe("generate — agent path", () => {
  test("happy path: workspace→start→prompt→read→close, marked extraction", async () => {
    const r = await rig();
    const input = writeInput(r, "in.json", { context: "hello world" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(0);
    const gen = res.json as Record<string, unknown>;
    expect(gen.ok).toBe(true);
    expect(gen.command).toBe("generate");
    expect(gen.result).toBe("Fixture generated text.");
    expect(gen.provider).toBe("agent:claude");
    expect(gen.path).toBe("agent");
    const methods = r.fake.calls.map((c) => c.method);
    expect(methods).toContain("server.agent_manifests");
    expect(methods).toContain("workspace.create");
    expect(methods).toContain("agent.start");
    expect(methods).toContain("agent.prompt");
    expect(methods).toContain("agent.read");
    expect(methods).toContain("workspace.close");
    const prompt = r.fake.calls.find((c) => c.method === "agent.prompt");
    const wait = prompt?.params.wait as { until: string[] };
    expect(wait.until).toEqual(["idle", "done", "blocked"]);
    const read = r.fake.calls.find((c) => c.method === "agent.read");
    expect(read?.params.source).toBe("recent");
    expect(read?.params.strip_ansi).toBe(true);
  });

  test("agent blocked during prompt → agent_blocked error", async () => {
    const r = await rig();
    r.fake.state.promptAgentStatus = "blocked";
    const input = writeInput(r, "in.json", { context: "x" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(1);
    const err = JSON.parse(res.stderr) as {
      error: { code: string; kind?: string; agent?: string };
    };
    expect(err.error.code).toBe("agent_blocked");
    expect(err.error.kind).toBe("agent_execution");
    expect(err.error.agent).toBe("tg-agent-fake");
  });

  test("agent.read failure → agent_read_failed", async () => {
    const r = await rig();
    r.fake.state.readError = { code: "read_failed", message: "pane gone" };
    const input = writeInput(r, "in.json", { context: "x" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(1);
    const err = JSON.parse(res.stderr) as { error: { code: string; message: string } };
    expect(err.error.code).toBe("agent_read_failed");
    expect(err.error.message).toContain("read_failed: pane gone");
  });

  test("missing required input field → input_missing_field", async () => {
    const r = await rig();
    const input = writeInput(r, "in.json", { instruction: "x" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(1);
    const err = JSON.parse(res.stderr) as { error: { code: string; message: string } };
    expect(err.error.code).toBe("input_missing_field");
    expect(err.error.message).toContain("context");
  });

  test("unknown input field → input_unknown_field", async () => {
    const r = await rig();
    const input = writeInput(r, "in.json", { context: "x", bogus: "y" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(1);
    const err = JSON.parse(res.stderr) as { error: { code: string } };
    expect(err.error.code).toBe("input_unknown_field");
  });

  test("unknown task and unusable provider → usage/domain errors", async () => {
    const r = await rig();
    const badTask = await runCli(["generate", "--task", "bogus"], r.env);
    expect(badTask.status).toBe(2);
    const input = writeInput(r, "in.json", { context: "x" });
    const noProvider = await runCli(
      [
        "generate", "--task", "thread_title",
        "--provider", "agent:nonexistent",
        "--input", input,
      ],
      r.env,
    );
    expect(noProvider.status).toBe(1);
    const err = JSON.parse(noProvider.stderr) as { error: { code: string } };
    expect(err.error.code).not.toBe("input_required");
  });

  test("--raw emits the bare result string", async () => {
    const r = await rig();
    const input = writeInput(r, "in.json", { context: "x" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input, "--raw"],
      r.env,
    );
    expect(res.status).toBe(0);
    expect(res.stdout.trim()).toBe("Fixture generated text.");
  });
});

describe("generate — api path", () => {
  test("openai-compatible generator over loopback HTTP", async () => {
    const dir = tempDir();
    const hits: string[] = [];
    const server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      fetch(req) {
        hits.push(`${req.method} ${new URL(req.url).pathname}`);
        return Response.json({
          choices: [{ message: { content: "api generated title" } }],
        });
      },
    });
    cleanups.push(() => server.stop(true));
    const port = server.port;
    expect(port).toBeGreaterThan(0);

    const r = await rig({
      apiGenerators: [
        {
          id: "fake",
          kind: "openai",
          endpoint: `http://127.0.0.1:${port}/v1`,
          enabled: true,
          model: "fake-model",
          keyEnv: "TEXTGEN_TEST_KEY",
        },
      ],
      defaultProvider: "api:fake",
    });
    const env = { ...r.env, TEXTGEN_TEST_KEY: "sk-test-fixture" };
    const input = writeInput(r, "in.json", { context: "api context" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      env,
    );
    expect(res.status).toBe(0);
    const gen = res.json as Record<string, unknown>;
    expect(gen.result).toBe("api generated title");
    expect(gen.path).toBe("api");
    expect(gen.provider).toBe("api:fake");
    expect(hits).toContain("POST /v1/chat/completions");
    void dir;
  });

  test("non-loopback http endpoint is rejected", async () => {
    const r = await rig({
      apiGenerators: [
        {
          id: "bad",
          kind: "openai",
          endpoint: "http://example.com/v1",
          enabled: true,
          model: "m",
        },
      ],
      defaultProvider: "api:bad",
    });
    const input = writeInput(r, "in.json", { context: "x" });
    const res = await runCli(
      ["generate", "--task", "thread_title", "--input", input],
      r.env,
    );
    expect(res.status).toBe(1);
  });
});

describe("git-context", () => {
  test("collects status/diff/log/pr via sibling git fixture", async () => {
    const r = await rig();
    const res = await runCli(
      ["git-context", "--task", "commit_message", "--git-pane", "pane-1"],
      r.env,
    );
    expect(res.status).toBe(0);
    const ctx = res.json as Record<string, unknown>;
    expect(ctx.ok).toBe(true);
    expect(ctx.command).toBe("git-context");
    const sources = ctx.sources as string[];
    expect(sources.some((s) => s.startsWith("git-v1:"))).toBe(true);
    const input = ctx.input as Record<string, unknown>;
    expect(input.diff).toBeTruthy();
    expect(ctx.branch).toBe("feature/fixture");
  });

  test("missing git plugin reports structured resolution failure", async () => {
    const r = await rig();
    const badRoot = path.join(tempDir(), "no-such-plugin");
    const res = await runCli(
      [
        "git-context",
        "--task", "commit_message",
        "--git-pane", "pane-1",
        "--git-root", badRoot,
      ],
      r.env,
    );
    expect(res.status).toBe(1);
    const err = JSON.parse(res.stderr) as { error: { message: string } };
    expect(err.error.message).toContain("rebuildup.git");
  });
});

describe("config", () => {
  test("show reflects defaults; set-default-provider persists", async () => {
    const r = await rig();
    const show = await runCli(["config", "show"], r.env);
    expect(show.status).toBe(0);
    const shown = show.json?.config as Record<string, unknown>;
    expect(shown.defaultProvider ?? null).toBeNull();

    const set = await runCli(
      ["config", "set-default-provider", "agent:codex"],
      r.env,
    );
    expect(set.status).toBe(0);

    const show2 = await runCli(["config", "show"], r.env);
    const shown2 = show2.json?.config as Record<string, unknown>;
    expect(shown2.defaultProvider).toBe("agent:codex");
    // Secrets never appear in config output.
    expect(show2.stdout).not.toContain("key");
  });

  test("add/remove-api-generator roundtrip", async () => {
    const r = await rig();
    const add = await runCli(
      [
        "config", "add-api-generator",
        "--id", "mine",
        "--kind", "openai",
        "--endpoint", "https://api.example.com/v1",
        "--model", "m1",
      ],
      r.env,
    );
    expect(add.status).toBe(0);
    const show = await runCli(["config", "show"], r.env);
    const cfg = show.json?.config as { apiGenerators: { id: string }[] };
    expect(cfg.apiGenerators.map((g) => g.id)).toContain("mine");

    const del = await runCli(["config", "remove-api-generator", "mine"], r.env);
    expect(del.status).toBe(0);
    const show2 = await runCli(["config", "show"], r.env);
    const cfg2 = show2.json?.config as { apiGenerators: { id: string }[] };
    expect(cfg2.apiGenerators.map((g) => g.id)).not.toContain("mine");
  });
});

describe("watch-next-prompt", () => {
  test("--once trigger → next_prompt.generated + metadata report", async () => {
    const r = await rig();
    r.fake.state.subscribeEvents = [
      {
        event: "pane.agent_status_changed",
        data: { pane_id: "pane-1", agent_status: "idle" },
      },
    ];
    const res = await runCli(
      ["watch-next-prompt", "--pane", "pane-1", "--once"],
      r.env,
    );
    expect(res.status).toBe(0);
    const types = res.lines.map((l) => l.type);
    expect(types).toContain("watch.started");
    expect(types).toContain("next_prompt.triggered");
    expect(types).toContain("next_prompt.generated");
    expect(types).toContain("watch.stopped");
    const stopped = res.lines.find((l) => l.type === "watch.stopped");
    expect(stopped?.stopped).toBe("once");
    expect(stopped?.generated).toBe(1);
    const meta = r.fake.calls.find((c) => c.method === "pane.report_metadata");
    expect(meta).toBeDefined();
    const tokens = meta?.params.tokens as Record<string, string>;
    expect(tokens.textgen_next_prompt).toBeTruthy();
  });

  test("subscribe RPC error → watch.error event, exit 0", async () => {
    const r = await rig();
    r.fake.state.subscribeError = {
      code: "subscribe_denied",
      message: "fixture subscribe failure",
    };
    const res = await runCli(
      ["watch-next-prompt", "--pane", "pane-1", "--once"],
      r.env,
    );
    expect(res.status).toBe(0);
    const types = res.lines.map((l) => l.type);
    expect(types).toEqual(["watch.started", "watch.error", "watch.stopped"]);
    const errLine = res.lines.find((l) => l.type === "watch.error");
    expect(String(errLine?.error)).toContain("subscribe_denied");
  });

  test("target conflict is a synchronous CLI failure", async () => {
    const r = await rig();
    const missing = path.join(tempDir(), "missing", "herdr.sock");
    const res = await runCli(
      ["watch-next-prompt", "--pane", "pane-1", "--socket", missing],
      r.env,
    );
    expect(res.status).toBe(1);
    expect(res.lines).toHaveLength(0);
    const err = JSON.parse(res.stderr) as { error: { message: string } };
    expect(err.error.message).toContain("conflicts with ambient HERDR_SOCKET_PATH");
  });
});

describe("quota guard", () => {
  test("usage above threshold blocks with quota_exceeded; below passes", async () => {
    const r = await rig({
      guards: { quota: { enabled: true, maxUsedPercent: 50 } },
    });
    const input = writeInput(r, "in.json", { context: "x" });
    // Fixture usage plugin: claude → 80% (block), codex → 10% (pass).
    const blocked = await runCli(
      [
        "generate", "--task", "thread_title",
        "--provider", "agent:claude",
        "--input", input,
      ],
      r.env,
    );
    expect(blocked.status).toBe(1);
    const err = JSON.parse(blocked.stderr) as {
      error: { code: string; used_percent?: number };
    };
    expect(err.error.code).toBe("quota_exceeded");

    const allowed = await runCli(
      [
        "generate", "--task", "thread_title",
        "--provider", "agent:codex",
        "--input", input,
      ],
      r.env,
    );
    expect(allowed.status).toBe(0);
    expect((allowed.json as Record<string, unknown>).result).toBe(
      "Fixture generated text.",
    );
  });
});

describe("tui", () => {
  test("tui help prints usage", () => {
    const res = spawnSync(textgenBinary(), ["tui", "help"], {
      encoding: "utf8",
      env: testEnv({}),
      timeout: 15_000,
    });
    expect(res.status).toBe(0);
    expect(res.stdout).toContain("textgen");
  });

  test("non-TTY tui main falls back to plain capability list", async () => {
    const r = await rig();
    const res = await runCli(["tui", "main"], r.env);
    expect(res.status).toBe(0);
    expect(res.stdout).toContain("thread_title");
    expect(res.stdout).toContain("next_prompt");
    expect(res.stdout).toContain("hint:");
  });
});
