/**
 * TS↔Rust output-parity diff harness for rebuildup.controls (Issue #324).
 *
 * Modeled on tests/machines/diff.ts (#326) / diff-inbox.ts (#291).
 * The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/controls` + `packages` at the pinned
 * pre-removal commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/controls/src/cli.ts` (or `src/tui.ts` for the TUI
 * steps) and the shipped `plugins/controls/bin/controls` against the
 * SAME in-process fake herdr socket (HERDR_SOCKET_PATH), with per-side
 * isolated HERDR_PLUGIN_STATE_DIR/CONFIG_DIR.
 *
 * The fake socket is a newline-delimited JSON server (same wire shape
 * as tests/harness/fake-herdr.ts): `session.snapshot`, `agent.get`,
 * `agent.prompt`, `agent.wait`, `agent.send_keys`, `agent.read`,
 * `agent.rename`, `agent.start`, `plugin.pane.open`. Every request is
 * recorded; after each side's run the harness compares the recorded
 * `{method, params}` sequence as well as stdout/stderr/exit code, so
 * wire-level parity (not just rendered output) is verified.
 *
 * Every command's stdout AND stderr (exit code included) is compared
 * after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile fields (generated_at ISO dates, the random
 *     `start` agent name `<kind>-<hex4>`),
 *   - scrubbing tmp paths (socket path, per-side state/config dirs,
 *     the extracted TS root, the Rust binary path).
 *
 * Documented intentional divergences (normalized on both sides):
 *   - `usage`/help text names the invocation: TS prints
 *     `bun run src/cli.ts …` / `bun run src/tui.ts …`, the native
 *     binary prints `controls …` (scrubString maps the TS prefixes).
 *   - TUI non-TTY fallback hint: TS prints `CLI: bun run src/cli.ts
 *     <cmd>`; Rust prints `CLI: controls <cmd>` (same scrub).
 *   - `read --no-strip-ansi`: the pinned TS listed the flag in the
 *     value-flags set so it could never reach `flags` — it always
 *     exited 2 or was ignored, contradicting
 *     docs/contracts/integrity/controls-v1.md. Rust implements the documented
 *     boolean flag; those steps are excluded from parity and covered
 *     by tests/controls/native.test.ts instead.
 *   - Transport-error text is runtime-specific (`connect ENOENT` vs
 *     `io: …`); normalized — `kind: session_unreachable` is contract.
 *
 * Usage:
 *   bun tests/controls/diff.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/controls/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/controls/native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { pluginBinary } from "../harness/plugin-bin";
import { herdrSocketEndpoint, testEnv } from "../harness/test-env";

const REPO_ROOT = path.join(import.meta.dir, "../..");

// --- args -----------------------------------------------------------------

const args = process.argv.slice(2);
function argValue(flag: string): string | undefined {
  const i = args.indexOf(flag);
  return i === -1 ? undefined : args[i + 1];
}
const keepTmp = args.includes("--keep");

// --- resolve TS commit ----------------------------------------------------

function git(...gitArgs: string[]): string {
  const out = spawnSync("git", gitArgs, { cwd: REPO_ROOT, encoding: "utf8" });
  if (out.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")} failed: ${out.stderr}`);
  }
  return (out.stdout ?? "").trim();
}

// The commit that deleted plugins/controls/src/cli.ts; its parent still
// has the full TS implementation. While the TS tree is still present
// (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/controls/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "controls-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/controls (TS sources) + packages/* (shared TS deps it
  // imports: herdr-client socket/target/snapshot, tui components).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/controls", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/controls/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/controls/src/tui.ts");
const rustBin = pluginBinary("controls");

// --- fake herdr socket ------------------------------------------------------
//
// Newline-delimited JSON, one request per connection (same wire contract
// as packages/herdr-client). State is a mutable `fake` object reset per
// scenario; `calls` accumulates and is sliced per side-run.

interface FakeAgent {
  pane_id: string;
  workspace_id: string;
  tab_id: string;
  agent: string;
  agent_status: string;
  state_change_seq: number;
  agent_session: { source: string; agent: string; kind: string; value: string } | null;
  interactive_ready: boolean;
  launch_pending: boolean;
}

interface RecordedCall {
  method: string;
  params: Record<string, unknown>;
}

interface FakeState {
  agents: FakeAgent[];
  /** session.name reported by session.snapshot. */
  sessionName: string;
  /** When set, session.snapshot returns this RPC error. */
  snapshotError?: { code: string; message: string };
  /** When set, agent.get returns this RPC error for EVERY target. */
  agentGetError?: { code: string; message: string };
  /** When set, agent.prompt returns this RPC error (post-resolution). */
  promptError?: { code: string; message: string };
  /** When set, agent.start returns this RPC error. */
  startError?: { code: string; message: string };
  /** When set, plugin.pane.open returns this RPC error. */
  paneOpenError?: { code: string; message: string };
  /** agent record returned inside agent.start's agent_started result. */
  startedAgent: FakeAgent;
}

function baseAgent(over: Partial<FakeAgent> = {}): FakeAgent {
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

const DEFAULT_STATE: FakeState = {
  agents: [baseAgent()],
  sessionName: "test-session",
  startedAgent: baseAgent({
    pane_id: "pane-9",
    agent: "codex",
    agent_session: { source: "test", agent: "codex", kind: "id", value: "sess-9" },
    state_change_seq: 1,
  }),
};

let fake: FakeState = structuredClone(DEFAULT_STATE);
const calls: RecordedCall[] = [];
let server: net.Server | null = null;
let socketPath = "";
let unreachable = false;

function findAgent(target: string): FakeAgent | undefined {
  return fake.agents.find((a) => a.pane_id === target || a.agent === target);
}

function handleMessage(
  method: string | undefined,
  params: Record<string, unknown>,
): { result?: unknown; error?: { code: string; message: string } } {
  switch (method) {
    case "session.snapshot": {
      if (fake.snapshotError) return { error: fake.snapshotError };
      const agentsMap: Record<string, FakeAgent> = {};
      for (const a of fake.agents) agentsMap[a.pane_id] = a;
      return {
        result: {
          snapshot: {
            session: { name: fake.sessionName },
            panes: fake.agents.map((a) => ({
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
      if (fake.agentGetError) return { error: fake.agentGetError };
      const agent = findAgent(String(params.target ?? ""));
      if (!agent) {
        return {
          error: { code: "agent_not_found", message: `no agent for target: ${params.target}` },
        };
      }
      return { result: { type: "agent_info", agent } };
    }
    case "agent.prompt": {
      if (fake.promptError) return { error: fake.promptError };
      const agent = findAgent(String(params.target ?? ""));
      if (agent?.agent_status === "blocked") {
        return { error: { code: "agent_blocked", message: "agent is blocked" } };
      }
      return {
        result: {
          type: "agent_prompted",
          target: params.target,
          accepted: true,
          ...(params.wait !== undefined ? { waited: true } : {}),
        },
      };
    }
    case "agent.wait":
      return { result: { type: "agent_waited", agent_status: "idle" } };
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
      if (fake.startError) return { error: fake.startError };
      return {
        result: {
          type: "agent_started",
          agent: fake.startedAgent,
          argv: params.args ?? [],
        },
      };
    }
    case "plugin.pane.open": {
      if (fake.paneOpenError) return { error: fake.paneOpenError };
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
}

async function startFakeHerdr(): Promise<void> {
  const dir = mkdtempSync(path.join(tmpdir(), "controls-diff-sock-"));
  socketPath = path.join(dir, "fake-herdr.sock");
  const srv = net.createServer((conn) => {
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
        const { result, error } = handleMessage(message.method, params);
        conn.write(
          `${JSON.stringify(error ? { id: message.id, error } : { id: message.id, result })}\n`,
        );
      }
    });
  });
  server = srv;
  await new Promise<void>((resolveListen, rejectListen) => {
    srv.once("error", rejectListen);
    srv.listen(herdrSocketEndpoint(socketPath), () => resolveListen());
  });
}

// --- runners ---------------------------------------------------------------

interface RunResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

interface Step {
  /** argv for the Rust binary (includes leading `tui` for TUI steps). */
  rs: string[];
  /** argv for `bun <tsScript> ...` (defaults to rs argv on cli.ts) */
  ts?: string[];
  /** TS entry script (default cli.ts; TUI steps use tui.ts) */
  tsScript?: "cli" | "tui";
  /** stdin mode (default "ignore" → non-TTY) */
  stdin?: "ignore" | "pipe";
}

function runTs(step: Step, env: Record<string, string>): Promise<RunResult> {
  const script = step.tsScript === "tui" ? tsTui : tsCli;
  const argv = step.ts ?? step.rs;
  return runProc(["bun", script, ...argv], env, step.stdin ?? "ignore");
}
function runRust(step: Step, env: Record<string, string>): Promise<RunResult> {
  return runProc([rustBin, ...step.rs], env, step.stdin ?? "ignore");
}
async function runProc(
  cmd: string[],
  env: Record<string, string>,
  stdinMode: "ignore" | "pipe",
): Promise<RunResult> {
  const proc = Bun.spawn(cmd, {
    env,
    stdout: "pipe",
    stderr: "pipe",
    stdin: stdinMode === "ignore" ? "ignore" : "pipe",
  });
  if (stdinMode === "pipe" && proc.stdin) proc.stdin.end();
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

interface Dirs {
  stateDir: string;
  configDir: string;
}
function freshDirs(tag: string): Dirs {
  const dir = mkdtempSync(path.join(tmpdir(), `controls-diff-${tag}-`));
  return { stateDir: path.join(dir, "state"), configDir: path.join(dir, "config") };
}

function cliEnv(dirs: Dirs): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: socketPath,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
    HERDR_PLUGIN_CONFIG_DIR: dirs.configDir,
  });
}

// --- normalization ----------------------------------------------------------

const VOLATILE_KEYS = new Set(["generated_at"]);
const ISO_TS = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/;
// `start` without --name generates `<kind>-<4 hex>` on both sides with
// independent RNG — normalize the shape, not the value.
const AUTO_NAME = /^[a-z][a-z0-9_-]{0,31}-[0-9a-f]{4}$/;

let scrubPaths: string[] = [];
function scrubPathsInit(tsDirs: Dirs, rsDirs: Dirs) {
  const sockDir = path.dirname(socketPath);
  const candidates = [
    sockDir,
    tsDirs.stateDir,
    tsDirs.configDir,
    rsDirs.stateDir,
    rsDirs.configDir,
    rustBin,
    tsRoot,
    tsCli,
    tsTui,
  ];
  scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
}

function scrubString(s: string): string {
  let out = s;
  for (const p of scrubPaths) {
    if (p && out.includes(p)) out = out.split(p).join("<tmp>");
  }
  return (
    out
      // Usage/help/fallback strings name the CLI invocation: TS prints
      // `bun run src/cli.ts …` / `bun run src/tui.ts …`, the shipped
      // binary prints `controls …`.
      .split("bun run src/cli.ts")
      .join("controls")
      .split("bun run src/tui.ts")
      .join("controls tui")
      .split("bun <tmp>/plugins/controls/src/cli.ts")
      .join("controls")
      .split("bun <tmp>/plugins/controls/src/tui.ts")
      .join("controls tui")
      // Transport-error text is runtime-specific, not contract: node
      // reports `connect ENOENT <path>`, Rust reports
      // `io: No such file or directory (os error 2)`. The structured
      // `kind: session_unreachable` is what callers branch on.
      .replace(/connect ENOENT \S+/g, "connect <err>")
      .replace(/io: No such file or directory \(os error 2\)/g, "connect <err>")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

function normalize(value: unknown, key?: string): unknown {
  if (typeof value === "string") {
    if (key !== undefined && VOLATILE_KEYS.has(key)) return "<volatile>";
    if (ISO_TS.test(value)) return "<volatile>";
    if (AUTO_NAME.test(value)) return "<auto-name>";
    return scrubString(value);
  }
  if (Array.isArray(value)) {
    return value.map((v) => normalize(v));
  }
  if (value !== null && typeof value === "object") {
    const src = value as Record<string, unknown>;
    const keys = Object.keys(src).sort();
    const out: Record<string, unknown> = {};
    for (const k of keys) {
      // Additive capability fields (`build` provenance ADR-0037,
      // `command_metadata` #263) postdate the pinned TS snapshot;
      // covered by dedicated contract tests.
      if (k === "build" || k === "command_metadata") continue;
      out[scrubString(k)] = normalize(src[k], k);
    }
    return out;
  }
  return value;
}

function parseJsonOrText(stdout: string): unknown {
  try {
    return JSON.parse(stdout);
  } catch {
    return stdout.split("\n").map((line) => {
      const t = line.trim();
      if (t === "") return "";
      try {
        return normalize(JSON.parse(t));
      } catch {
        return scrubString(t);
      }
    });
  }
}

// stderr carries either nothing (success), a single-line JSON error
// envelope `{contract, ok:false, error:{...}}`, or plain text (TUI
// usage/unknown-command, spawn diagnostics). Normalize per line with a
// whole-stdout JSON fast path.
function normalizeStderr(stderr: string): unknown {
  const trimmed = stderr.trim();
  if (trimmed === "") return "";
  try {
    return normalize(JSON.parse(trimmed));
  } catch {
    return trimmed.split("\n").map((line) => {
      const t = line.trim();
      if (t === "") return "";
      try {
        return normalize(JSON.parse(t));
      } catch {
        return scrubString(t);
      }
    });
  }
}

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  setup?: () => void;
  steps: Step[];
}

const BLOCKED = baseAgent({ agent_status: "blocked", state_change_seq: 9 });
const WORKING = baseAgent({ agent_status: "working", state_change_seq: 11 });
const NO_SESSION = baseAgent({
  agent: "aider",
  agent_session: null,
  state_change_seq: 3,
});
const OTHER_SESSION = baseAgent({
  agent_session: { source: "test", agent: "claude", kind: "path", value: "/tmp/sess-2" },
});

function resetFake(over: Partial<FakeState> = {}): void {
  fake = { ...structuredClone(DEFAULT_STATE), ...over };
  calls.length = 0;
}

const SCENARIOS: Scenario[] = [
  {
    name: "usage-errors",
    steps: [
      // No args → help on stdout, exit 0.
      { rs: [] },
      { rs: ["help"] },
      { rs: ["--help"] },
      { rs: ["-h"] },
      { rs: ["bogus"] },
      // send/command/wait/interrupt/read/rename/start arity + flag errors.
      { rs: ["send"] },
      { rs: ["send", "pane-1"] },
      { rs: ["send", "pane-1", "hi", "--wait-until", "bogus"] },
      { rs: ["send", "pane-1", "hi", "--expect-state-seq", "-1"] },
      { rs: ["send", "pane-1", "hi", "--timeout-ms", "abc"] },
      { rs: ["command", "pane-1"] },
      { rs: ["command", "pane-1", "not-a-command"] },
      { rs: ["wait"] },
      { rs: ["wait", "pane-1", "extra"] },
      { rs: ["wait", "pane-1", "--until", "bogus"] },
      { rs: ["interrupt"] },
      { rs: ["interrupt", "pane-1", "extra"] },
      { rs: ["read"] },
      { rs: ["read", "pane-1", "--source", "bogus"] },
      { rs: ["read", "pane-1", "--format", "bogus"] },
      { rs: ["read", "pane-1", "--lines", "-1"] },
      { rs: ["rename", "pane-1"] },
      { rs: ["rename", "pane-1", "--name", "x", "--clear"] },
      { rs: ["start"] },
      { rs: ["start", "pane-9"] },
      { rs: ["start", "pane-9", "--agent"] },
      { rs: ["start", "pane-9", "--agent", "claude", "--name", "Bad Name!"] },
      { rs: ["start", "pane-9", "--agent", "claude", "--permission-mode", "bogus"] },
      { rs: ["start", "pane-9", "--agent", "claude", "--resume", "x", "--resume-from", "pane-1"] },
      { rs: ["start", "pane-9", "--agent", "claude", "--timeout-ms", "100"] },
      { rs: ["start", "pane-9", "--agent", "claude", "extra"] },
      // TUI entry: unknown subcommand is a usage error on both sides.
      { rs: ["tui", "bogus"], tsScript: "tui", ts: ["bogus"] },
      { rs: ["tui", "--help"], tsScript: "tui", ts: ["--help"] },
    ],
  },
  {
    name: "capability",
    steps: [{ rs: ["capability"] }, { rs: ["capability", "extra"] }],
  },
  {
    name: "send-basic",
    setup: () => resetFake(),
    steps: [
      { rs: ["send", "pane-1", "hello world"] },
      // Target by agent name resolves identically.
      { rs: ["send", "claude", "hi"] },
      // --wait / --wait-until / --timeout-ms wire params.
      { rs: ["send", "pane-1", "hi", "--wait"] },
      {
        rs: [
          "send",
          "pane-1",
          "hi",
          "--wait-until",
          "idle",
          "--wait-until",
          "working",
          "--timeout-ms",
          "5000",
        ],
      },
      { rs: ["send", "pane-1", "hi", "--timeout-ms", "0"] },
    ],
  },
  {
    name: "send-guards",
    setup: () => resetFake(),
    steps: [
      // Unknown target → agent_not_found RPC kind.
      { rs: ["send", "pane-99", "hi"] },
      // Matching expectations pass; mismatches abort stale_generation
      // BEFORE the agent.prompt call (verified via recorded calls).
      {
        rs: [
          "send",
          "pane-1",
          "hi",
          "--expect-pane",
          "pane-1",
          "--expect-state-seq",
          "7",
          "--expect-agent-session",
          "sess-1",
        ],
      },
      { rs: ["send", "pane-1", "hi", "--expect-pane", "pane-2"] },
      { rs: ["send", "pane-1", "hi", "--expect-state-seq", "8"] },
      { rs: ["send", "pane-1", "hi", "--expect-agent-session", "other"] },
    ],
  },
  {
    name: "send-blocked",
    setup: () => resetFake({ agents: [BLOCKED] }),
    steps: [{ rs: ["send", "pane-1", "hi"] }, { rs: ["command", "pane-1", "/model"] }],
  },
  {
    name: "command-passthrough",
    setup: () => resetFake(),
    steps: [
      { rs: ["command", "pane-1", "/model"] },
      { rs: ["command", "pane-1", "/model", "opus", "--wait"] },
      { rs: ["command", "pane-1", "/review", "this", "diff"] },
      // Not slash-prefixed → usage error before any socket call.
      { rs: ["command", "pane-1", "model"] },
    ],
  },
  {
    name: "wait",
    setup: () => resetFake({ agents: [WORKING] }),
    steps: [
      { rs: ["wait", "pane-1"] },
      { rs: ["wait", "pane-1", "--until", "idle"] },
      { rs: ["wait", "pane-1", "--until", "idle", "--until", "done", "--timeout-ms", "3000"] },
      { rs: ["wait", "claude"] },
    ],
  },
  {
    name: "interrupt",
    setup: () => resetFake(),
    steps: [
      // Default key is esc.
      { rs: ["interrupt", "pane-1"] },
      { rs: ["interrupt", "pane-1", "--key", "ctrl-c"] },
      { rs: ["interrupt", "pane-1", "--key", "ctrl-c", "--key", "esc"] },
      { rs: ["interrupt", "pane-1", "--keys", "ctrl-c, esc ,"] },
    ],
  },
  {
    name: "read",
    setup: () => resetFake(),
    steps: [
      { rs: ["read", "pane-1"] },
      { rs: ["read", "pane-1", "--source", "visible"] },
      { rs: ["read", "pane-1", "--source", "detection", "--lines", "50"] },
      { rs: ["read", "pane-1", "--format", "ansi"] },
      // DOCUMENTED DIVERGENCE: the pinned TS listed `--no-strip-ansi` in
      // the value-flags set, so the flag could never reach `flags` — it
      // always exited 2 ("requires a value") or was silently ignored,
      // contradicting docs/contracts/integrity/controls-v1.md ("--no-strip-ansi
      // forces strip_ansi=false"). The Rust port implements the
      // documented contract (boolean flag → strip_ansi:false on the
      // wire). Covered by tests/controls/native.test.ts instead of
      // parity.
    ],
  },
  {
    name: "rename",
    setup: () => resetFake(),
    steps: [
      { rs: ["rename", "pane-1", "--name", "worker-1"] },
      { rs: ["rename", "pane-1", "--clear"] },
      { rs: ["rename", "claude", "--name", "boss"] },
    ],
  },
  {
    name: "start-basic",
    setup: () => resetFake(),
    steps: [
      { rs: ["start", "pane-9", "--agent", "claude", "--name", "worker-1"] },
      // Auto name is RNG — normalized via AUTO_NAME scrub.
      { rs: ["start", "pane-9", "--agent", "codex"] },
      { rs: ["start", "pane-9", "--agent", "Claude"] },
      {
        rs: [
          "start",
          "pane-9",
          "--agent",
          "claude",
          "--name",
          "full-1",
          "--model",
          "opus",
          "--reasoning",
          "high",
          "--permission-mode",
          "full-access",
        ],
      },
      // --arg repeat + --unsafe-args flag wire through to args.
      {
        rs: [
          "start",
          "pane-9",
          "--agent",
          "claude",
          "--name",
          "args-1",
          "--arg",
          "--verbose",
          "--arg",
          "x=1",
          "--unsafe-args",
        ],
      },
      // --timeout-ms within herdr bounds.
      { rs: ["start", "pane-9", "--agent", "claude", "--name", "t-1", "--timeout-ms", "30000"] },
      // Post-launch wait.
      {
        rs: [
          "start",
          "pane-9",
          "--agent",
          "claude",
          "--name",
          "w-1",
          "--wait",
          "--wait-until",
          "idle",
          "--wait-timeout-ms",
          "2000",
        ],
      },
    ],
  },
  {
    name: "start-resume",
    setup: () =>
      resetFake({
        agents: [baseAgent(), OTHER_SESSION],
      }),
    steps: [
      // --resume <value> literal.
      { rs: ["start", "pane-9", "--agent", "claude", "--name", "r-1", "--resume", "sess-abc"] },
      // --resume-from resolves the source agent's session; kind "path".
      {
        rs: ["start", "pane-9", "--agent", "claude", "--name", "r-2", "--resume-from", "pane-1"],
      },
      // pane-1's session reports agent "claude"; --agent aider mismatches
      // → resume_session_mismatch. The no-session source case lives in
      // the dedicated scenario below.
      {
        rs: ["start", "pane-9", "--agent", "aider", "--name", "r-3", "--resume-from", "pane-1"],
      },
      // Provider mismatch on resume-from → resume_session_mismatch.
      {
        rs: ["start", "pane-9", "--agent", "codex", "--name", "r-4", "--resume-from", "pane-1"],
      },
    ],
  },
  {
    name: "start-resume-nosession",
    setup: () => resetFake({ agents: [NO_SESSION] }),
    steps: [
      {
        rs: ["start", "pane-9", "--agent", "aider", "--name", "r-5", "--resume-from", "pane-1"],
      },
    ],
  },
  {
    name: "start-errors",
    setup: () => resetFake(),
    steps: [
      // Unsupported launch option for the kind → structured error.
      {
        rs: ["start", "pane-9", "--agent", "gemini", "--name", "e-1", "--permission-mode", "auto"],
      },
    ],
  },
  {
    name: "rpc-errors",
    // agent.get fails for every target → kind preserved.
    setup: () =>
      resetFake({ agentGetError: { code: "session_locked", message: "session is locked" } }),
    steps: [
      { rs: ["send", "pane-1", "hi"] },
      { rs: ["wait", "pane-1"] },
      { rs: ["rename", "pane-1", "--clear"] },
    ],
  },
  {
    name: "snapshot-degraded",
    // session.snapshot fails → identity falls back to env/default session
    // name; operations still succeed (snapshot is display metadata).
    setup: () =>
      resetFake({ snapshotError: { code: "snapshot_unsupported", message: "no snapshot" } }),
    steps: [{ rs: ["send", "pane-1", "hi"] }, { rs: ["wait", "pane-1"] }],
  },
  {
    name: "prompt-rpc-error",
    setup: () =>
      resetFake({ promptError: { code: "agent_not_ready", message: "agent not ready" } }),
    steps: [{ rs: ["send", "pane-1", "hi"] }],
  },
  {
    name: "start-rpc-error",
    setup: () => resetFake({ startError: { code: "pane_not_found", message: "no such pane" } }),
    steps: [{ rs: ["start", "pane-9", "--agent", "claude", "--name", "e-2"] }],
  },
  {
    name: "unreachable",
    // Dead socket path: every socket call fails transport →
    // session_unreachable. capability must still work offline.
    steps: [{ rs: ["capability"] }, { rs: ["send", "pane-1", "hi"] }, { rs: ["wait", "pane-1"] }],
    setup: () => {
      // Point the env at a nonexistent socket for this scenario only.
      unreachable = true;
    },
  },
  {
    name: "tui-non-tty",
    setup: () => resetFake(),
    steps: [
      // Piped stdin → honest plain-text agent list (no fake TUI).
      { rs: ["tui", "main"], tsScript: "tui", ts: ["main"] },
      { rs: ["tui"], tsScript: "tui", ts: [] },
      // `open` action helper → plugin.pane.open through the socket.
      { rs: ["tui", "open"], tsScript: "tui", ts: ["open"] },
    ],
  },
];

// --- runner -----------------------------------------------------------------

const tsState = freshDirs("ts");
const rsState = freshDirs("rs");

await startFakeHerdr();
scrubPathsInit(tsState, rsState);

let failures = 0;
let comparisons = 0;

function envFor(dirs: Dirs): Record<string, string> {
  if (unreachable) {
    return testEnv({
      HERDR_SOCKET_PATH: path.join(path.dirname(socketPath), "dead.sock"),
      HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
      HERDR_PLUGIN_CONFIG_DIR: dirs.configDir,
    });
  }
  return cliEnv(dirs);
}

async function runScenario(sc: Scenario): Promise<void> {
  resetFake();
  unreachable = false;
  sc.setup?.();
  for (const [i, step] of sc.steps.entries()) {
    // Snapshot the recorded-call cursor so each side is compared on
    // exactly the calls its own run made.
    const tsEnv = envFor(tsState);
    const tsCallsStart = calls.length;
    const ts = await runTs(step, tsEnv);
    const tsCalls = calls.slice(tsCallsStart);

    const rsEnv = envFor(rsState);
    const rsCallsStart = calls.length;
    const rs = await runRust(step, rsEnv);
    const rsCalls = calls.slice(rsCallsStart);

    comparisons += 1;
    const label = `${sc.name}#${i + 1} ${step.rs.join(" ")}`;
    const tsNorm = {
      status: ts.status,
      stdout: normalize(parseJsonOrText(ts.stdout)),
      stderr: normalizeStderr(ts.stderr),
      calls: tsCalls.map((c) => ({ method: c.method, params: normalize(c.params) })),
    };
    const rsNorm = {
      status: rs.status,
      stdout: normalize(parseJsonOrText(rs.stdout)),
      stderr: normalizeStderr(rs.stderr),
      calls: rsCalls.map((c) => ({ method: c.method, params: normalize(c.params) })),
    };
    const tsJson = JSON.stringify(tsNorm, null, 2);
    const rsJson = JSON.stringify(rsNorm, null, 2);
    if (tsJson !== rsJson) {
      failures += 1;
      console.log(`FAIL ${label}`);
      console.log(`--- ts ---\n${tsJson}`);
      console.log(`--- rs ---\n${rsJson}`);
    } else {
      console.log(`ok   ${label}`);
    }
  }
}

for (const sc of SCENARIOS) {
  await runScenario(sc);
}

await new Promise<void>((resolveClose) => {
  if (server) server.close(() => resolveClose());
  else resolveClose();
});
if (!keepTmp) {
  try {
    rmSync(work, { recursive: true, force: true });
  } catch {
    /* ignore */
  }
} else {
  console.log(`kept tmp dir: ${work}`);
}

console.log(
  `\n${comparisons - failures}/${comparisons} comparisons identical` +
    (failures > 0 ? ` — ${failures} FAILED` : ""),
);
process.exit(failures > 0 ? 1 : 0);
