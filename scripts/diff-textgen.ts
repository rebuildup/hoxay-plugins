/**
 * TS↔Rust output-parity diff harness for rebuildup.textgen
 * (Issue #331).
 *
 * Modeled on scripts/diff-handoff.ts (#330) / diff-automations.ts
 * (#329). The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/textgen` + `packages` at the pinned
 * pre-removal commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/textgen/src/cli.ts` / `src/tui.ts` and the shipped
 * `plugins/textgen/bin/textgen` against IDENTICAL fixtures:
 *
 *   - per-side fake herdr sockets serving server.agent_manifests /
 *     session.snapshot / workspace.create / agent.start /
 *     agent.prompt / agent.read / workspace.close / pane.read /
 *     pane.report_metadata / plugin.pane.open / events.subscribe;
 *     every call is recorded for comparison. Agent-path fixtures are
 *     scripted per step (marked output, blocked status, start/read
 *     failures, busy-retry) so both runtimes walk identical wire
 *     conversations,
 *   - per-side fixture SIBLING plugins discovered through the real
 *     sibling-plugin resolution path: `HERDR_PLUGIN_ROOT` points at
 *     `<side>/plugroot/textgen` (Rust) / `<tsRoot>/plugins/textgen`
 *     (TS — its pluginRoot() honors the same env), so both runtimes
 *     resolve `<side>/plugroot/{git,usage}` /
 *     `<tsRoot>/plugins/{git,usage}` whose `src/cli.ts` prints canned
 *     git-v1 / usage-v1 JSON — identical answers per side while the
 *     full discovery→spawn→parse path is exercised,
 *   - a shared loopback HTTP server (http://127.0.0.1:<port>) answering
 *     OpenAI/Anthropic-shaped completions for the ADR-0018 api path —
 *     plain http is allowed for loopback endpoints by policy,
 *   - per-side config dirs (`HERDR_PLUGIN_CONFIG_DIR`) seeded with
 *     identical config.json where a scenario needs apiGenerators or
 *     guard overrides; `config` subcommands mutate them for real.
 *
 * Every step's stdout AND stderr (exit code included) plus the fake
 * socket calls recorded during the step are compared after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile values: ISO timestamps (per-path value
 *     versioning), `elapsed_ms`, generated agent names, tmp paths,
 *     runtime transport text.
 *
 * Usage:
 *   bun scripts/diff-textgen.ts [--ts-commit <sha>] [--keep] [--only <substr>]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/textgen/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/textgen-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { herdrSocketEndpoint, testEnv } from "../tests/helpers/test-env";
import { textgenBinary } from "../tests/helpers/textgen-bin";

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

// The commit that deleted plugins/textgen/src/cli.ts; its parent
// still has the full TS implementation. While the TS tree is still
// present (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/textgen/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "textgen-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/textgen (TS sources) + packages/* (shared TS deps:
  // herdr-client socket/target/pluginroot, tui for the TUI path).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/textgen", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/textgen/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/textgen/src/tui.ts");
const rustBin = textgenBinary();

// --- fixture sibling plugins ------------------------------------------------
//
// Sibling-plugin resolution (`pluginroot.ts`/`pluginroot.rs`) discovers
// `plugins/{git,usage}` (TS: import.meta.dir/HERDR_PLUGIN_ROOT-relative;
// Rust: `HERDR_PLUGIN_ROOT=<side>/plugroot/textgen` → `<side>/plugroot/<dir>`)
// and runs their public CLIs. Both runtimes get IDENTICAL fixture
// plugins printing canned JSON, so sibling answers are identical per
// side while the full discovery→spawn→parse→contract-check path is
// exercised.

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
// Fixture rebuildup.usage for the textgen parity harness: answers the
// read-only \`quota --provider <kind>\` contract (herdr-plugins.usage/v1).
const args = process.argv.slice(2);
const providerIdx = args.indexOf("--provider");
const kind = providerIdx === -1 ? "" : args[providerIdx + 1] ?? "";
const pct = kind === "codex" ? 10 : 80;
const status = kind === "gemini" ? "no_credential" : "ok";
process.stdout.write(JSON.stringify({
  contract: "herdr-plugins.usage/v1",
  providers: [{
    provider: kind === "" ? "unknown" : kind,
    status,
    windows: status === "ok" ? [{ id: "window-1", used_percent: pct }] : [],
  }],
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

// TS side: pluginRoot() honors HERDR_PLUGIN_ROOT →
// <tsRoot>/plugins/textgen, so siblings live at <tsRoot>/plugins/<dir>.
writeFixturePlugin(path.join(tsRoot, "plugins"), "git", "rebuildup.git", GIT_FIXTURE);
writeFixturePlugin(path.join(tsRoot, "plugins"), "usage", "rebuildup.usage", USAGE_FIXTURE);

// Per-side plugroot for the Rust binary: <side>/plugroot/textgen is the
// HERDR_PLUGIN_ROOT; its parent supplies the sibling dirs.
function makePlugRoot(sideDir: string): string {
  const plugroot = path.join(sideDir, "plugroot");
  const textgenDir = path.join(plugroot, "textgen");
  mkdirSync(textgenDir, { recursive: true });
  writeFixturePlugin(plugroot, "git", "rebuildup.git", GIT_FIXTURE);
  writeFixturePlugin(plugroot, "usage", "rebuildup.usage", USAGE_FIXTURE);
  return textgenDir;
}

// --- fixture git repository (convention files) -------------------------------
//
// gitcontext reads convention files from the repo root the git plugin
// reports. Both sides point at this ONE shared dir so contents are
// identical; the path is scrubbed to <tmp> in comparisons.

const gitRepo = path.join(work, "gitrepo");
mkdirSync(gitRepo, { recursive: true });
writeFileSync(
  path.join(gitRepo, "AGENTS.md"),
  "# Fixture conventions\n\n- Use conventional commits.\n- Keep PR titles under 72 chars.\n",
);

// Shared fixture git plugin for explicit --git-root overrides: BOTH
// sides resolve the SAME absolute path (resolved_via "override"), so
// the echoed plugin_root is identical without semantic scrubbing.
const sharedGitPlugin = path.join(work, "shared", "git");
writeFixturePlugin(path.dirname(sharedGitPlugin), "git", "rebuildup.git", GIT_FIXTURE);

// --- fake herdr socket -------------------------------------------------------

interface FakeCall {
  method: string;
  params: unknown;
}

interface FakeHerdr {
  socketPath: string;
  calls: FakeCall[];
  /** Per-step scripted behavior; mutated between steps on BOTH sides. */
  state: FakeState;
  close: () => Promise<void>;
}

interface FakeState {
  /** server.agent_manifests payload; "error" → RPC error; null → omit manifests key path handled below. */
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
  closeError: { code: string; message: string } | null;
  /** events pushed after an events.subscribe ack (in order). */
  subscribeEvents: { event: string; data: Record<string, unknown> }[];
  subscribeError: { code: string; message: string } | null;
  paneReadText: string;
}

function defaultFakeState(): FakeState {
  return {
    manifests: [
      { agent: "claude", warning: "fixture manifest warning" },
      { agent: "codex", source: "fixture", source_kind: "builtin" },
    ],
    agentReadText: marked("Fixture generated text.\nSecond line of output."),
    promptAgentStatus: "idle",
    promptError: null,
    promptRaceFailures: 0,
    startError: null,
    startBusyFailures: 0,
    createError: null,
    readError: null,
    closeError: null,
    subscribeEvents: [],
    subscribeError: null,
    paneReadText: "fixture pane scrollback\nuser: previous turn\nassistant: done",
  };
}

/** Wrap provider text in the TEXTGEN result markers the agent path extracts. */
function marked(inner: string): string {
  return `scrollback noise before\n<<<TEXTGEN_RESULT>>>\n${inner}\n<<<TEXTGEN_END>>>\nscrollback after\n`;
}

const rpcError = (code: string, message: string) => ({ code, message });

async function makeFakeHerdr(sockDir: string): Promise<FakeHerdr> {
  const calls: FakeCall[] = [];
  const socketPath = path.join(sockDir, "herdr.sock");
  mkdirSync(sockDir, { recursive: true });
  const state = defaultFakeState();

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "server.agent_manifests":
        if (state.manifests === "error") {
          return { error: rpcError("manifests_failed", "fixture manifests failure") };
        }
        return { result: { manifests: state.manifests } };
      case "session.snapshot":
        return {
          result: {
            snapshot: {
              session: { name: "agents" },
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
            error: rpcError("agent_pane_busy", "agent_pane_busy: not an available shell"),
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
            error: rpcError("agent_not_ready", "not an active named agent"),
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
        return { result: { type: "agent_read", read: { text: state.agentReadText } } };
      case "workspace.close":
        if (state.closeError) return { error: state.closeError };
        return { result: { type: "workspace_closed", workspace_id: params.workspace_id } };
      case "pane.read":
        return { result: { type: "pane_read", read: { text: state.paneReadText } } };
      case "pane.report_metadata":
        return { result: { type: "metadata_reported", pane_id: params.pane_id } };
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
    let subscribeHandled = false;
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

        // events.subscribe is long-lived: ack, then stream scripted
        // events. The connection stays open until the client closes.
        if (message.method === "events.subscribe" && !subscribeHandled) {
          subscribeHandled = true;
          if (state.subscribeError) {
            conn.write(`${JSON.stringify({ id: message.id, error: state.subscribeError })}\n`);
            continue;
          }
          conn.write(`${JSON.stringify({ id: message.id, result: { subscription: "sub-1" } })}\n`);
          const events = state.subscribeEvents;
          setTimeout(() => {
            for (const ev of events) {
              conn.write(`${JSON.stringify({ event: ev.event, data: ev.data })}\n`);
            }
            // Stream end: watchers that never trigger must still exit.
            setTimeout(() => conn.end(), 200);
          }, 30);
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
    server.listen(herdrSocketEndpoint(socketPath), () => resolveListen());
  });

  return {
    socketPath,
    calls,
    state,
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}

// --- loopback HTTP fixture (api path, ADR-0018) -------------------------------
//
// One shared server for both sides: the endpoint lives in each side's
// config.json and is identical, so both runtimes hit the same fixture.
// Responses are keyed off the request's `model` field:
//   fake-model       → valid completion text
//   err500-model     → HTTP 500
//   badjson-model    → HTTP 200 non-JSON body
//   empty-model      → HTTP 200 JSON with no text content

const API_TEXT = "API-generated fixture text.\nWith a second line.";
const API_LIST = '["feat: first candidate", "fix: second candidate"]';
const API_PR = '{"title":"Fixture PR title","body":"Fixture PR body\\n\\nDetails here."}';

function apiContentFor(model: string): { status: number; body: string } {
  const openai = (content: string) =>
    JSON.stringify({ choices: [{ message: { role: "assistant", content } }] });
  const anthropic = (text: string) => JSON.stringify({ content: [{ type: "text", text }] });
  // The server cannot know which API shape the caller used; serve a
  // body that satisfies BOTH extractors: choices[0].message.content
  // for openai-compatible, content[{type:text,text}] for anthropic.
  // extract_api_text reads only its own kind's fields, so emitting
  // both is harmless and keeps one fixture for all kinds.
  const dual = (text: string) =>
    JSON.stringify({
      choices: [{ message: { role: "assistant", content: text } }],
      content: [{ type: "text", text }],
    });
  void openai;
  void anthropic;
  if (model === "err500-model") return { status: 500, body: "fixture server error" };
  if (model === "badjson-model") return { status: 200, body: "this is not json" };
  if (model === "empty-model") {
    return {
      status: 200,
      body: JSON.stringify({ choices: [{ message: { content: "" } }], content: [] }),
    };
  }
  let text = API_TEXT;
  if (model === "list-model") text = API_LIST;
  if (model === "pr-model") text = API_PR;
  return { status: 200, body: dual(text) };
}

let apiPort = 0;
const apiServer = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    let model = "";
    try {
      const body = (await req.json()) as { model?: string };
      model = body.model ?? "";
    } catch {
      /* non-JSON request */
    }
    const { status, body } = apiContentFor(model);
    return new Response(body, { status, headers: { "content-type": "application/json" } });
  },
});
apiPort = apiServer.port ?? 0;
const apiBase = `http://127.0.0.1:${apiPort}`;

// --- per-side environment -----------------------------------------------------

interface SideDirs {
  stateDir: string;
  configDir: string;
  plugroot: string;
  xdgDir: string;
  homeDir: string;
  sockDir: string;
  cwd: string;
}

function freshDirs(tag: string): SideDirs {
  const dir = mkdtempSync(path.join(tmpdir(), `textgen-diff-${tag}-`));
  return {
    stateDir: path.join(dir, "state"),
    configDir: path.join(dir, "config"),
    plugroot: "", // filled below
    xdgDir: path.join(dir, "xdg"),
    homeDir: path.join(dir, "home"),
    sockDir: path.join(dir, "sock"),
    cwd: path.join(dir, "cwd"),
  };
}

const fakes: FakeHerdr[] = [];
const tsDirs = freshDirs("ts");
const rsDirs = freshDirs("rs");
// TS plugroot: HERDR_PLUGIN_ROOT=<tsRoot>/plugins/textgen (the real
// extracted plugin — its TUI spawns <root>/src/cli.ts); siblings were
// written next to it above. Rust gets a dedicated fixture plugroot.
rsDirs.plugroot = makePlugRoot(path.join(work, "rs-side"));
tsDirs.plugroot = path.join(tsRoot, "plugins", "textgen");
mkdirSync(tsDirs.configDir, { recursive: true });
mkdirSync(rsDirs.configDir, { recursive: true });
mkdirSync(tsDirs.cwd, { recursive: true });
mkdirSync(rsDirs.cwd, { recursive: true });

let tsFake: FakeHerdr;
let rsFake: FakeHerdr;
let missingSock = "";

function sideEnv(dirs: SideDirs, fake: FakeHerdr, plugroot: string): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    HERDR_PLUGIN_ROOT: plugroot,
    HERDR_PLUGIN_CONFIG_DIR: dirs.configDir,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
    XDG_CONFIG_HOME: dirs.xdgDir,
    XDG_STATE_HOME: path.join(dirs.xdgDir, "state"),
    HOME: dirs.homeDir,
    TEXTGEN_FAKE_KEY: "fixture-api-key-0123456789",
    GIT_FIXTURE_REPO: gitRepo,
  });
}

// --- config seeding ------------------------------------------------------------

function writeSideConfig(dirs: SideDirs, value: Record<string, unknown>): void {
  mkdirSync(dirs.configDir, { recursive: true });
  writeFileSync(path.join(dirs.configDir, "config.json"), `${JSON.stringify(value, null, 2)}\n`);
}

/** Identical config.json on both sides (paths scrubbed in output). */
function syncConfig(value: Record<string, unknown>): void {
  writeSideConfig(tsDirs, value);
  writeSideConfig(rsDirs, value);
}

function apiGeneratorsConfig(): Record<string, unknown> {
  return {
    apiGenerators: [
      {
        id: "fake",
        kind: "openai",
        endpoint: `${apiBase}/v1`,
        enabled: true,
        model: "fake-model",
        keyEnv: "TEXTGEN_FAKE_KEY",
      },
      {
        id: "fake-anth",
        kind: "anthropic",
        endpoint: apiBase,
        enabled: true,
        model: "fake-model",
      },
      {
        id: "fake-nokey",
        kind: "openai",
        endpoint: `${apiBase}/v1`,
        enabled: true,
        model: "fake-model",
        keyEnv: "TEXTGEN_MISSING_KEY",
      },
      {
        id: "fake-insecure",
        kind: "openai",
        endpoint: "http://example.com/v1",
        enabled: true,
        model: "fake-model",
        keyEnv: "TEXTGEN_FAKE_KEY",
      },
      {
        id: "fake-disabled",
        kind: "openai",
        endpoint: `${apiBase}/v1`,
        enabled: false,
        model: "fake-model",
        keyEnv: "TEXTGEN_FAKE_KEY",
      },
    ],
  };
}

// --- input fixtures -------------------------------------------------------------

function writeInput(dirs: SideDirs, name: string, value: Record<string, unknown>): string {
  const file = path.join(dirs.cwd, name);
  writeFileSync(file, `${JSON.stringify(value)}\n`);
  return name; // relative — identical argv on both sides
}

const INPUTS: Record<string, Record<string, unknown>> = {
  "in-title.json": { context: "User asked how to configure the plugin." },
  "in-branch.json": { instruction: "keep it short" },
  "in-commit.json": { diff: "diff --git a/x b/x\n+x", candidates: 3 },
  "in-pr.json": { instruction: "mention the fixture" },
  "in-review.json": { target: "PR #12", instructions: "focus on tests", cwd: "/fixture/repo" },
  "in-next.json": { context: "agent finished implementing the feature" },
  "in-secret.json": { context: "key is sk-abcdefghijklmnopqrstuvwxyz123456" },
  "in-badfield.json": { context: "x", bogus_field: "y" },
};
for (const [name, value] of Object.entries(INPUTS)) {
  writeInput(tsDirs, name, value);
  writeInput(rsDirs, name, value);
}

// --- runners -----------------------------------------------------------------

interface RunResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

interface Step {
  /** argv for the Rust binary (includes the `tui` subcommand) */
  rs: string[];
  /** argv for the TS entry script (defaults to rs argv on cli.ts) */
  ts?: string[] | undefined;
  /** TS entry script (default cli.ts; `tui` uses tui.ts) */
  tsScript?: "cli" | "tui";
  /** extra env merged into both sides (placeholders resolved per side) */
  env?: Record<string, string>;
  /** env keys removed for this step on both sides */
  envUnset?: string[];
  /** fake-herdr state patch applied to BOTH sides before the step */
  fake?: Partial<FakeState>;
  /**
   * Skip id harvesting — textgen has no persisted dynamic ids, kept
   * for parity with the handoff harness shape.
   */
  noHarvest?: boolean;
}

async function runProc(
  cmd: string[],
  env: Record<string, string>,
  cwd: string | undefined,
): Promise<RunResult> {
  const proc = Bun.spawn(cmd, {
    env,
    ...(cwd === undefined ? {} : { cwd }),
    stdout: "pipe",
    stderr: "pipe",
    stdin: "ignore",
  });
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

function runTs(step: Step, env: Record<string, string>, cwd: string): Promise<RunResult> {
  const script = step.tsScript === "tui" ? tsTui : tsCli;
  const argv = step.ts ?? step.rs;
  // The TS TUI shells out to `bun <pluginRoot>/src/cli.ts`; the shared
  // env HERDR_PLUGIN_ROOT already points at <tsRoot>/plugins/textgen.
  return runProc(["bun", script, ...argv], env, cwd);
}
function runRust(step: Step, env: Record<string, string>, cwd: string): Promise<RunResult> {
  return runProc([rustBin, ...step.rs], env, cwd);
}

// --- normalization ----------------------------------------------------------

function safeRealpath(p: string): string {
  try {
    return realpathSync(p);
  } catch {
    return p;
  }
}

// Sibling-plugin roots are echoed in git-context output
// (`git_plugin.plugin_root`); the TS and Rust fixture dirs differ
// physically, so map each to a semantic token BEFORE the generic
// <tmp> path scrub.
const tsGitRoot = path.join(tsRoot, "plugins", "git");
const tsUsageRoot = path.join(tsRoot, "plugins", "usage");
const rsGitRoot = path.join(work, "rs-side", "plugroot", "git");
const rsUsageRoot = path.join(work, "rs-side", "plugroot", "usage");
const semanticScrubs: [string, string][] = [
  [tsGitRoot, "<sibling-git>"],
  [rsGitRoot, "<sibling-git>"],
  [tsUsageRoot, "<sibling-usage>"],
  [rsUsageRoot, "<sibling-usage>"],
];

let scrubReplacements: [string, string][] = [];
function scrubPathsInit() {
  const candidates = [
    tsRoot,
    safeRealpath(tsRoot),
    tsCli,
    tsTui,
    rustBin,
    safeRealpath(rustBin),
    path.join(work, "ts-side"),
    path.join(work, "rs-side"),
    path.join(work, "shared"),
    gitRepo,
    apiBase,
    ...[tsDirs, rsDirs].flatMap((d) => [
      d.stateDir,
      d.configDir,
      d.plugroot,
      d.xdgDir,
      d.homeDir,
      d.sockDir,
      d.cwd,
      path.join(d.xdgDir, "herdr"),
    ]),
    ...fakes.flatMap((f) => [path.dirname(f.socketPath)]),
  ];
  const scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
  scrubReplacements = [
    ...semanticScrubs,
    ...scrubPaths.map((p) => [p, "<tmp>"] as [string, string]),
  ];
}

function scrubString(s: string): string {
  let out = s;
  for (const [from, to] of scrubReplacements) {
    if (out.includes(from)) out = out.split(from).join(to);
  }
  return (
    out
      // Usage/help/hint strings name the invocation differently per runtime.
      .split("bun run src/cli.ts")
      .join("textgen")
      .split("bun src/cli.ts")
      .join("textgen")
      .split("bun run src/tui.ts")
      .join("textgen tui")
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
      .replace(/ENOENT: no such file or directory, open '[^']*'/g, "<io>")
      .replace(/ENOENT: no such file or directory, [^\n]*/g, "<io>")
      // JSON parse diagnostics differ per runtime.
      .replace(/is not valid JSON: .*/g, "is not valid JSON: <json-err>")
      .replace(/Unexpected token.*$/g, "<json-err>")
      .replace(/JSON Parse error: .*/g, "<json-err>")
      // Sibling-plugin spawn errors embed fixture paths differently.
      .replace(/plugin cli timed out after \d+ms/g, "plugin cli timed out")
      .replace(/plugin CLI timed out after \d+ms/g, "plugin CLI timed out")
      // ureq vs fetch transport-error wording for the api path.
      .replace(/error sending request for url \(https?:\/\/[^)]+\)/g, "<reqerr>")
      .replace(/error trying to connect: [^\n]*/g, "<reqerr>")
      .replace(/dns error: [^\n]*/g, "<reqerr>")
      .replace(/connection (refused|reset|closed)[^\n]*/gi, "<connerr>")
      .replace(/unable to connect[^\n]*/gi, "<connerr>")
      .replace(/fetch failed[^\n]*/gi, "<connerr>")
      .replace(/ECONNREFUSED[^\n]*/g, "<connerr>")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;
/** Generated agent names: `textgen-<task-slug>-<base36 epoch>`; the slug
 * alternation keeps doc paths like `0018-textgen-api-credential-boundary.md`
 * from matching. */
const AGENT_NAME_RE =
  /\btextgen-(?:thread-title|branch-name|commit-message|pr-content|review-guide|next-prompt)-[0-9a-z]+\b/g;

type SideNormalizer = (value: unknown, path?: string) => unknown;

function makeNormalizer(): SideNormalizer {
  const agentMap = new Map<string, string>();
  // Timestamps are occurrence-indexed per JSON path: every emitted
  // timestamp field is a fresh now() on both runtimes, so the nth
  // emission at a path must carry the nth label. Value-versioning
  // desynchronizes whenever one side's two emits collide within the
  // same millisecond while the other's do not.
  const tsVersions = new Map<string, number>();
  const mapAgent = (name: string): string => {
    let v = agentMap.get(name);
    if (v === undefined) {
      v = `<agent${agentMap.size + 1}>`;
      agentMap.set(name, v);
    }
    return v;
  };
  const tsLabel = (path: string, _value: string): string => {
    const n = (tsVersions.get(path) ?? 0) + 1;
    tsVersions.set(path, n);
    return `<ts:${path}#${n}>`;
  };
  const normString = (s: string, path: string): string => {
    let out = scrubString(s);
    out = out.replace(AGENT_NAME_RE, (m) => mapAgent(m));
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
    if (typeof value === "number") {
      // Wall-clock duration — never contract.
      const key = path === "" ? "" : path.slice(path.lastIndexOf(".") + 1);
      if (key === "elapsed_ms") return "<ms>";
      // pane.report_metadata seq is wall-clock-derived per side.
      if (key === "seq") return "<volatile>";
      return value;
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

const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();

function parseJsonOrText(stdout: string): unknown {
  try {
    return JSON.parse(stdout);
  } catch {
    return stdout;
  }
}

function normalizeStdout(norm: SideNormalizer, stdout: string): unknown {
  // JSONL streams (watch) compare line-by-line like stderr.
  const trimmed = stdout.trim();
  if (trimmed.includes("\n")) {
    const lines = trimmed.split("\n");
    const allJson = lines.every((l) => {
      try {
        JSON.parse(l);
        return true;
      } catch {
        return false;
      }
    });
    if (allJson && lines.length > 1) {
      return lines.map((l) => norm(JSON.parse(l)));
    }
  }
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

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  steps: Step[];
  /** config.json seeded identically on both sides before the scenario. */
  config?: Record<string, unknown>;
}

const SCENARIOS: Scenario[] = [
  {
    name: "meta",
    steps: [
      { rs: ["capability"] },
      { rs: ["help"] },
      { rs: ["--help"] },
      { rs: ["bogus-command"] },
      { rs: ["generate"] },
      { rs: ["config"] },
      { rs: ["git-context"] },
      { rs: ["watch-next-prompt"] },
      // capability without a reachable socket → transport failure parity
      {
        rs: ["capability", "--socket", "{missingSock}"],
        fake: { manifests: "error" },
      },
      // manifests RPC error → unverified availability, still ok
      { rs: ["capability"], fake: { manifests: "error" } },
    ],
  },
  {
    name: "config",
    steps: [
      { rs: ["config", "show"] },
      { rs: ["config", "set-default-provider"] },
      { rs: ["config", "set-default-provider", "agent:claude"] },
      { rs: ["config", "set-default-model"] },
      { rs: ["config", "set-default-model", "fixture-model"] },
      { rs: ["config", "show"] },
      { rs: ["config", "add-api-generator"] },
      {
        rs: [
          "config",
          "add-api-generator",
          "--id",
          "local",
          "--kind",
          "openai",
          "--endpoint",
          "http://127.0.0.1:11434/v1",
          "--model",
          "qwen-fixture",
          "--key-env",
          "TEXTGEN_FAKE_KEY",
        ],
      },
      {
        rs: [
          "config",
          "add-api-generator",
          "--id",
          "local",
          "--kind",
          "bogus-kind",
          "--endpoint",
          "http://127.0.0.1:11434/v1",
        ],
      },
      { rs: ["config", "show"] },
      { rs: ["config", "remove-api-generator"] },
      { rs: ["config", "remove-api-generator", "local"] },
      { rs: ["config", "remove-api-generator", "absent-id"] },
      { rs: ["config", "show"] },
      { rs: ["config", "bogus-sub"] },
    ],
  },
  {
    name: "generate-errors",
    steps: [
      // task/flag validation — before any provider work
      { rs: ["generate", "--task", "bogus"] },
      { rs: ["generate", "--task"] },
      { rs: ["generate", "--task", "thread_title"] }, // empty stdin → input_required
      {
        rs: ["generate", "--task", "thread_title", "--input", "missing-file.json"],
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-badfield.json"],
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-secret.json"],
      },
      // provider resolution failures
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "bogus",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "review_guide",
          "--input",
          "in-review.json",
          "--provider",
          "api:fake",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "agent:gemini",
        ],
      },
      // expensive-task opt-in policy
      {
        rs: ["generate", "--task", "review_guide", "--input", "in-review.json"],
      },
      {
        rs: [
          "generate",
          "--task",
          "review_guide",
          "--input",
          "in-review.json",
          "--allow-expensive",
        ],
      },
      // git-pane on a non-git task
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--git-pane",
          "pane-1",
        ],
      },
    ],
  },
  {
    name: "generate-agent",
    steps: [
      // happy path: default resolution → first manifest agent (claude)
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
      },
      // explicit provider kinds + bare name + api-shaped ref on agent task
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "agent:codex",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "codex",
        ],
      },
      // --raw emits the bare validated text
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json", "--raw"],
      },
      // model flag on agent path → warning, not silent apply
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--model",
          "sonnet-x",
        ],
      },
      // text_list output via --- separators
      {
        rs: ["generate", "--task", "commit_message", "--input", "in-commit.json"],
        fake: {
          agentReadText: marked("feat: add thing\n\nbody text\n---\nfix: repair other\n\nmore"),
        },
      },
      // text_list via JSON array
      {
        rs: ["generate", "--task", "commit_message", "--input", "in-commit.json"],
        fake: { agentReadText: marked('["feat: json one", "fix: json two", "chore: json three"]') },
      },
      // pr_content JSON shape
      {
        rs: ["generate", "--task", "pr_content", "--input", "in-pr.json"],
        fake: {
          agentReadText: marked('{"title":"Fixture title","body":"Fixture body\\n\\nDetails."}'),
        },
      },
      // pr_content fallback: title line + body
      {
        rs: ["generate", "--task", "pr_content", "--input", "in-pr.json"],
        fake: { agentReadText: marked("Plain title line\n\nPlain body line one\nline two") },
      },
      // output validation failures
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { agentReadText: "no markers here at all" },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { agentReadText: marked("") },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { agentReadText: marked("x".repeat(201)) },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { agentReadText: marked("has ```fence``` inside") },
      },
      // agent-path transport failures
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { promptAgentStatus: "blocked" },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { startError: { code: "agent_start_failed", message: "unknown agent kind" } },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { createError: { code: "workspace_failed", message: "cannot create workspace" } },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { readError: { code: "read_failed", message: "pane gone" } },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { closeError: { code: "close_failed", message: "close refused" } },
      },
      // transient races: busy shell once, prompt-registration once
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { startBusyFailures: 1 },
      },
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { promptRaceFailures: 1 },
      },
      // manifests unreachable → availability unverified warning
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
        fake: { manifests: "error" },
      },
    ],
  },
  {
    name: "generate-api",
    steps: [
      // seeded apiGenerators config (written before this scenario)
      { rs: ["config", "show"] },
      // openai path success
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake",
        ],
      },
      // anthropic path success (kind drives request shape + headers)
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake-anth",
        ],
      },
      // bare generator id resolves to api candidate
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "fake",
        ],
      },
      // list + pr_content shapes over api
      {
        rs: [
          "generate",
          "--task",
          "commit_message",
          "--input",
          "in-commit.json",
          "--provider",
          "api:fake",
          "--model",
          "list-model",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "pr_content",
          "--input",
          "in-pr.json",
          "--provider",
          "api:fake",
          "--model",
          "pr-model",
        ],
      },
      // credential + endpoint policy + provider errors
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake-nokey",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake-insecure",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake",
          "--model",
          "err500-model",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake",
          "--model",
          "badjson-model",
        ],
      },
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake",
          "--model",
          "empty-model",
        ],
      },
      // disabled generator is not a candidate
      {
        rs: [
          "generate",
          "--task",
          "thread_title",
          "--input",
          "in-title.json",
          "--provider",
          "api:fake-disabled",
        ],
      },
      // agent-only task rejects api path
      {
        rs: [
          "generate",
          "--task",
          "next_prompt",
          "--input",
          "in-next.json",
          "--provider",
          "api:fake",
        ],
      },
      // defaultProvider api:fake → api path without --provider
      {
        rs: ["generate", "--task", "thread_title", "--input", "in-title.json"],
      },
    ],
    config: { ...apiGeneratorsConfig(), defaultProvider: "api:fake" },
  },
  {
    name: "git-context",
    steps: [
      { rs: ["git-context", "--task", "branch_name", "--git-pane", "pane-1"] },
      { rs: ["git-context", "--task", "commit_message", "--git-pane", "pane-1"] },
      // empty staged diff → unstaged fallback + scope note
      { rs: ["git-context", "--task", "commit_message", "--git-pane", "pane-empty"] },
      { rs: ["git-context", "--task", "pr_content", "--git-pane", "pane-1"] },
      // no compare base → warning + worktree diff fallback
      { rs: ["git-context", "--task", "pr_content", "--git-pane", "pane-2"] },
      // error paths
      { rs: ["git-context", "--task", "thread_title", "--git-pane", "pane-1"] },
      { rs: ["git-context", "--task", "branch_name"] },
      { rs: ["git-context", "--task", "bogus", "--git-pane", "pane-1"] },
      { rs: ["git-context", "--task", "branch_name", "--git-pane", "pane-broken"] },
      { rs: ["git-context", "--task", "branch_name", "--git-pane", "pane-bare"] },
      { rs: ["git-context", "--task", "branch_name", "--git-pane", "pane-badcontract"] },
      {
        rs: [
          "git-context",
          "--task",
          "branch_name",
          "--git-pane",
          "pane-1",
          "--git-root",
          "{missingSock}",
        ],
      },
      // explicit --git-root override → resolved_via "override"
      {
        rs: [
          "git-context",
          "--task",
          "branch_name",
          "--git-pane",
          "pane-1",
          "--git-root",
          "{sharedGit}",
        ],
      },
    ],
  },
  {
    name: "generate-git",
    steps: [
      // git adapter feeds task inputs; explicit input overrides
      {
        rs: ["generate", "--task", "branch_name", "--git-pane", "pane-1"],
      },
      {
        rs: [
          "generate",
          "--task",
          "commit_message",
          "--git-pane",
          "pane-1",
          "--input",
          "in-commit.json",
        ],
        fake: { agentReadText: marked("feat: staged work\n\nbody\n---\nfix: alt") },
      },
      // pr_content through the full git-context + agent pipeline
      {
        rs: ["generate", "--task", "pr_content", "--git-pane", "pane-1"],
        fake: { agentReadText: marked('{"title":"T","body":"B"}') },
      },
      // git collection failure surfaces as git_cli_failed
      {
        rs: ["generate", "--task", "branch_name", "--git-pane", "pane-broken"],
      },
      // explicit input wins over collected fields (diff override)
      {
        rs: [
          "generate",
          "--task",
          "commit_message",
          "--git-pane",
          "pane-1",
          "--input",
          "in-commit.json",
        ],
        fake: { agentReadText: marked('["only: one"]') },
      },
    ],
  },
  {
    name: "watch",
    steps: [
      { rs: ["watch-next-prompt"] },
      // unreachable socket → transport failure before subscribe
      { rs: ["watch-next-prompt", "--pane", "pane-1", "--socket", "{missingSock}"] },
      // subscribe RPC error → watch.error event, exit 0
      {
        rs: ["watch-next-prompt", "--pane", "pane-1", "--once"],
        fake: {
          subscribeError: { code: "subscribe_denied", message: "fixture subscribe failure" },
        },
      },
      // happy path: working→idle trigger → context read → generate → metadata
      {
        rs: ["watch-next-prompt", "--pane", "pane-1", "--once"],
        fake: {
          subscribeEvents: [
            {
              event: "pane.agent_status_changed",
              data: { pane_id: "pane-9", agent_status: "idle" },
            },
            {
              event: "pane.agent_status_changed",
              data: { pane_id: "pane-1", agent_status: "idle" },
            },
          ],
          agentReadText: marked("What would you like to work on next?"),
        },
      },
      // static --input skips pane.read
      {
        rs: ["watch-next-prompt", "--pane", "pane-1", "--once", "--input", "in-next.json"],
        fake: {
          subscribeEvents: [
            {
              event: "pane.agent_status_changed",
              data: { pane_id: "pane-1", agent_status: "done" },
            },
          ],
          agentReadText: marked("Next step suggestion."),
        },
      },
      // generate failure → next_prompt.error event, still exits via --once
      {
        rs: ["watch-next-prompt", "--pane", "pane-1", "--once", "--provider", "bogus"],
        fake: {
          subscribeEvents: [
            {
              event: "pane.agent_status_changed",
              data: { pane_id: "pane-1", agent_status: "idle" },
            },
          ],
        },
      },
      // non-trigger transitions + unrelated events → stream end exits
      {
        rs: ["watch-next-prompt", "--pane", "pane-1", "--once"],
        fake: {
          subscribeEvents: [
            {
              event: "pane.agent_status_changed",
              data: { pane_id: "pane-1", agent_status: "working" },
            },
            { event: "unrelated.event", data: { pane_id: "pane-1" } },
          ],
        },
      },
    ],
  },
  {
    name: "quota",
    steps: [
      // guards.quota.enabled + sibling usage fixture → claude at 80% > 50%
      {
        rs: [
          "generate",
          "--task",
          "review_guide",
          "--input",
          "in-review.json",
          "--allow-expensive",
        ],
      },
      // codex at 10% → under threshold → proceeds
      {
        rs: [
          "generate",
          "--task",
          "review_guide",
          "--input",
          "in-review.json",
          "--allow-expensive",
          "--provider",
          "agent:codex",
        ],
      },
      // usage plugin reports non-ok status → soft warning, proceeds
      {
        rs: [
          "generate",
          "--task",
          "review_guide",
          "--input",
          "in-review.json",
          "--allow-expensive",
          "--provider",
          "agent:gemini",
        ],
        fake: { manifests: [{ agent: "gemini" }, { agent: "codex" }] },
      },
    ],
    config: { guards: { quota: { enabled: true, maxUsedPercent: 50 } } },
  },
];

// --- TUI scenario (non-TTY plain-list fallback only) ---------------------------

async function runTuiScenario(): Promise<void> {
  const steps: Step[] = [
    { rs: ["tui", "help"], tsScript: "tui", ts: ["help"] },
    { rs: ["tui", "main"], tsScript: "tui", ts: ["main"] },
    { rs: ["tui", "bogus"], tsScript: "tui", ts: ["bogus"] },
    { rs: ["tui", "open"], tsScript: "tui", ts: ["open"] },
  ];
  for (const [i, step] of steps.entries()) {
    await runStep("tui", i, step);
  }
}

// --- per-step driver -------------------------------------------------------------

function applyFakePatch(fake: FakeHerdr, patch: Partial<FakeState> | undefined): void {
  // Every step starts from defaults so scripted state never leaks
  // into later steps; `patch` overlays the per-step fixture.
  Object.assign(fake.state, defaultFakeState(), patch);
}

function resolvePlaceholders(value: string, fake: FakeHerdr, dirs: SideDirs): string {
  return value
    .replaceAll("{sock}", fake.socketPath)
    .replaceAll("{missingSock}", missingSock)
    .replaceAll("{cwd}", dirs.cwd)
    .replaceAll("{sharedGit}", sharedGitPlugin)
    .replaceAll("{gitRepo}", gitRepo);
}

function applyStepEnv(
  base: Record<string, string>,
  step: Step,
  fake: FakeHerdr,
  dirs: SideDirs,
): Record<string, string> {
  const env = { ...base };
  for (const key of step.envUnset ?? []) delete env[key];
  if (step.env) {
    for (const [k, v] of Object.entries(step.env)) {
      env[k] = resolvePlaceholders(v, fake, dirs);
    }
  }
  return env;
}

function resolveArgs(argv: string[], fake: FakeHerdr, dirs: SideDirs): string[] {
  return argv.map((a) => resolvePlaceholders(a, fake, dirs));
}

let failures = 0;
let comparisons = 0;

async function runStep(scName: string, index: number, step: Step): Promise<void> {
  const label = `${scName}#${index + 1} ${step.rs.join(" ")}`;
  if (onlyFilter !== undefined && !label.includes(onlyFilter)) return;
  applyFakePatch(tsFake, step.fake);
  applyFakePatch(rsFake, step.fake);
  const tsStep: Step = {
    ...step,
    rs: resolveArgs(step.rs, tsFake, tsDirs),
    ts: step.ts ? resolveArgs(step.ts, tsFake, tsDirs) : undefined,
  };
  const rsStep: Step = {
    ...step,
    rs: resolveArgs(step.rs, rsFake, rsDirs),
    ts: step.ts ? resolveArgs(step.ts, rsFake, rsDirs) : undefined,
  };
  const tsCallsBefore = tsFake.calls.length;
  const rsCallsBefore = rsFake.calls.length;
  const [ts, rs] = await Promise.all([
    runTs(
      tsStep,
      applyStepEnv(sideEnv(tsDirs, tsFake, tsDirs.plugroot), tsStep, tsFake, tsDirs),
      tsDirs.cwd,
    ),
    runRust(
      rsStep,
      applyStepEnv(sideEnv(rsDirs, rsFake, rsDirs.plugroot), rsStep, rsFake, rsDirs),
      rsDirs.cwd,
    ),
  ]);
  const tsCalls = tsFake.calls.slice(tsCallsBefore);
  const rsCalls = rsFake.calls.slice(rsCallsBefore);

  comparisons += 1;
  const tsNormDoc = {
    status: ts.status,
    stdout: normalizeStdout(tsNorm, ts.stdout),
    stderr: normalizeStderr(tsNorm, ts.stderr),
    calls: normalizeCalls(tsNorm, tsCalls),
  };
  const rsNormDoc = {
    status: rs.status,
    stdout: normalizeStdout(rsNorm, rs.stdout),
    stderr: normalizeStderr(rsNorm, rs.stderr),
    calls: normalizeCalls(rsNorm, rsCalls),
  };
  const tsJson = JSON.stringify(tsNormDoc, null, 2);
  const rsJson = JSON.stringify(rsNormDoc, null, 2);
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

try {
  tsFake = await makeFakeHerdr(tsDirs.sockDir);
  rsFake = await makeFakeHerdr(rsDirs.sockDir);
  fakes.push(tsFake, rsFake);
  missingSock = path.join(work, "missing", "herdr.sock");

  // Config starts EMPTY on both sides (defaults); each scenario
  // re-seeds identically via its `config` field.
  syncConfig({});
  scrubPathsInit();

  for (const sc of SCENARIOS) {
    syncConfig(sc.config ?? {});
    for (const [i, step] of sc.steps.entries()) {
      await runStep(sc.name, i, step);
    }
  }
  syncConfig({});
  await runTuiScenario();
} finally {
  apiServer.stop();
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
