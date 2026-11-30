/**
 * TS↔Rust output-parity diff harness for rebuildup.automations
 * (Issue #329).
 *
 * Modeled on scripts/diff-checkpoints.ts (#328) / diff-secrets.ts
 * (#327). The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/automations` + `packages` at the
 * pinned pre-removal commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/automations/src/{cli,hook,tui}.ts` and the shipped
 * `plugins/automations/bin/automations` against IDENTICAL fixtures:
 *
 *   - per-side `HERDR_PLUGIN_STATE_DIR` seeded with a deterministic
 *     `state.json` (fixed task/run ids, computed past occurrences —
 *     this is what makes missed-materialization, fire-dedup, and
 *     run-history coverage deterministic without waiting on clocks),
 *   - per-side fake herdr sockets (explicit `--socket` path, XDG
 *     default socket, and the `--session agents` named-session
 *     socket), serving session.snapshot / agent.get / agent.prompt /
 *     agent.start / workspace.create / tab.create / pane.split /
 *     plugin.pane.open; every non-snapshot call is recorded for
 *     comparison,
 *   - per-side HOME/XDG dirs so `schedule status` launchd probing is
 *     identical (read-only `launchctl print`; install/uninstall are
 *     deliberately NOT exercised — they mutate the real OS scheduler).
 *
 * Every step's stdout AND stderr (exit code included) plus the fake
 * socket calls recorded during the step are compared after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile values: ISO timestamps (literals shared by
 *     both sides keep sequential `<ts><n>` labels for cross-reference
 *     parity; single-side `now()` samples flatten to `<ts>`),
 *     `task_<uuid>` / `run_<uuid>` / `auto-<hex>` ids (sequential
 *     per-side placeholders preserve cross-references), pids, runtime
 *     transport text,
 *   - scrubbing tmp paths (state/config/home dirs, socket dirs, the
 *     extracted TS root, the Rust binary).
 *
 * Dynamic ids: CLI-created task/run ids are random per side, so steps
 * reference `{t1}`/`{t2}`/… and `{r1}`/… placeholders resolved per
 * side from ids harvested (in first-appearance order) out of every
 * prior step's stdout+stderr+socket calls. Seeded ids are fixed
 * literals and need no placeholder.
 *
 * Usage:
 *   bun scripts/diff-automations.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/automations/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/automations-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { hostname, tmpdir } from "node:os";
import path from "node:path";
import { automationsBinary } from "../tests/helpers/automations-bin";
import { herdrSocketEndpoint, testEnv } from "../tests/helpers/test-env";

const REPO_ROOT = path.join(import.meta.dir, "..");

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

// The commit that deleted plugins/automations/src/cli.ts; its parent
// still has the full TS implementation. While the TS tree is still
// present (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/automations/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "automations-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/automations (TS sources) + packages/* (shared TS deps:
  // herdr-client, tui — the tui.ts import graph loads packages/tui
  // even on the non-TTY path).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/automations", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/automations/src/cli.ts");
const tsHook = path.join(tsRoot, "plugins/automations/src/hook.ts");
const tsTui = path.join(tsRoot, "plugins/automations/src/tui.ts");
const rustBin = automationsBinary();

// --- fake herdr sockets -----------------------------------------------------
//
// Per side: explicit socket + XDG default socket + `--session agents`
// named-session socket. `session.snapshot` serves a fixed pane/agent
// fixture; agent.get/agent.prompt succeed for known panes and for the
// `pane-new-*` ids the create-methods hand out, and fail honestly for
// `pane-gone`/`pane-closed`/unknown panes. All non-snapshot calls are
// recorded for comparison.

interface FakeCall {
  method: string;
  params: unknown;
}

interface FakeHerdr {
  socketPath: string;
  xdgHome: string;
  calls: FakeCall[];
  /** Flip the pane-2 agent status (pane-1 stays idle). */
  setAgentStatus: (paneId: string, status: string) => void;
  close: () => Promise<void>;
}

const AGENT_SESSION = {
  source: "diff-fixture",
  agent: "claude",
  kind: "session",
  value: "sess-fixture-1",
};

function agentRecord(paneId: string, workspaceId: string, tabId: string, status: string) {
  return {
    pane_id: paneId,
    workspace_id: workspaceId,
    tab_id: tabId,
    agent: "claude",
    agent_status: status,
    state_change_seq: 7,
    agent_session: AGENT_SESSION,
    interactive_ready: true,
    launch_pending: false,
  };
}

async function makeFakeHerdr(sockDir: string, xdgHome: string): Promise<FakeHerdr> {
  const calls: FakeCall[] = [];
  const socketPath = path.join(sockDir, "herdr.sock");
  const xdgHerdr = path.join(xdgHome, "herdr");
  const defaultSocket = path.join(xdgHerdr, "herdr.sock");
  const sessionSocket = path.join(xdgHerdr, "sessions", "agents", "herdr.sock");
  mkdirSync(sockDir, { recursive: true });
  for (const p of [socketPath, defaultSocket, sessionSocket]) {
    mkdirSync(path.dirname(p), { recursive: true });
  }

  // Mutable agent table. pane-1 idle, pane-2 flippable (event-fold
  // coverage), pane-gone/pane-closed/unknown → agent_not_found.
  // `pane-new-*` ids (workspace/tab/split results) are live by
  // construction — created panes have agents once agent.start ran.
  const agents = new Map<string, { status: string }>([
    ["pane-1", { status: "idle" }],
    ["pane-2", { status: "working" }],
    ["pane-3", { status: "idle" }],
  ]);

  const panes = [
    { pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1" },
    { pane_id: "pane-2", workspace_id: "ws-1", tab_id: "tab-1" },
    { pane_id: "pane-3", workspace_id: "ws-1", tab_id: "tab-2" },
    { pane_id: "pane-4", workspace_id: "ws-1", tab_id: "tab-2" },
  ];

  const findAgent = (target: string) => {
    if (agents.has(target)) {
      const ws = panes.find((p) => p.pane_id === target)?.workspace_id ?? "ws-1";
      const tab = panes.find((p) => p.pane_id === target)?.tab_id ?? "tab-1";
      return agentRecord(target, ws, tab, agents.get(target)?.status ?? "idle");
    }
    if (target.startsWith("pane-new-")) {
      return agentRecord(target, "ws-1", "tab-new-1", "idle");
    }
    return undefined;
  };

  const snapshotPayload = () => ({
    snapshot: {
      session: { name: "agents" },
      workspaces: [{ workspace_id: "ws-1", title: "ws" }],
      tabs: [
        { tab_id: "tab-1", workspace_id: "ws-1" },
        { tab_id: "tab-2", workspace_id: "ws-1" },
      ],
      panes,
      agents: Object.fromEntries([...agents.keys()].map((pid) => [pid, findAgent(pid)])),
    },
  });

  const rpcError = (code: string, message: string) => ({ code, message });

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "session.snapshot":
        return { result: snapshotPayload() };
      case "agent.get": {
        const agent = findAgent(String(params.target ?? ""));
        if (!agent) {
          return {
            error: rpcError("agent_not_found", `no agent for target: ${params.target}`),
          };
        }
        return { result: { type: "agent_info", agent } };
      }
      case "agent.prompt": {
        const target = String(params.target ?? "");
        if (target === "pane-blocked") {
          return { error: rpcError("agent_blocked", "agent is blocked") };
        }
        if (!findAgent(target)) {
          return {
            error: rpcError("agent_not_found", `no agent for target: ${params.target}`),
          };
        }
        return {
          result: { type: "agent_prompted", target: params.target, accepted: true },
        };
      }
      case "agent.start": {
        const paneId = String(params.pane_id ?? "pane-new-1");
        return {
          result: {
            type: "agent_started",
            agent: agentRecord(paneId, "ws-1", "tab-new-1", "idle"),
            argv: params.args ?? [],
          },
        };
      }
      case "workspace.create":
        return {
          result: {
            workspace: { workspace_id: "ws-new-1" },
            tab: { tab_id: "tab-new-1", workspace_id: "ws-new-1" },
            root_pane: {
              pane_id: "pane-new-1",
              workspace_id: "ws-new-1",
              tab_id: "tab-new-1",
            },
          },
        };
      case "tab.create": {
        const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
        return {
          result: {
            tab: { tab_id: "tab-new-2", workspace_id: ws },
            root_pane: { pane_id: "pane-new-2", workspace_id: ws, tab_id: "tab-new-2" },
          },
        };
      }
      case "pane.split": {
        const targetPane = String(params.target_pane_id ?? "pane-3");
        const src = panes.find((p) => p.pane_id === targetPane) ?? panes[2];
        return {
          result: {
            pane: {
              pane_id: "pane-new-3",
              workspace_id: src?.workspace_id ?? "ws-1",
              tab_id: src?.tab_id ?? "tab-2",
            },
          },
        };
      }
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

  const handler = (conn: net.Socket) => {
    let buffer = "";
    conn.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      let newline = buffer.indexOf("\n");
      while (newline !== -1) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        newline = buffer.indexOf("\n");
        if (!line.trim()) continue;
        let message: { id?: string; method?: string; params?: unknown };
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        const method = message.method ?? "";
        const params = (message.params ?? {}) as Record<string, unknown>;
        // session.snapshot is a read-only probe fired before every
        // delivery — identical on both sides by construction; skip it.
        if (method !== "session.snapshot") {
          calls.push({ method, params });
        }
        const { result, error } = handle(method, params);
        conn.write(
          `${JSON.stringify(error ? { id: message.id, error } : { id: message.id, result })}\n`,
        );
      }
    });
  };
  const servers: net.Server[] = [];
  for (const sock of [socketPath, defaultSocket, sessionSocket]) {
    const server = net.createServer(handler);
    await new Promise<void>((resolveListen, rejectListen) => {
      server.once("error", rejectListen);
      server.listen(herdrSocketEndpoint(sock), () => resolveListen());
    });
    servers.push(server);
  }
  return {
    socketPath,
    xdgHome,
    calls,
    setAgentStatus: (paneId, status) => {
      agents.set(paneId, { status });
    },
    close: () =>
      Promise.all(
        servers.map(
          (s) =>
            new Promise<void>((resolveClose) => {
              s.close(() => resolveClose());
              (s as unknown as { closeAllConnections?: () => void }).closeAllConnections?.();
            }),
        ),
      ).then(() => undefined),
  };
}

// --- seeded state ------------------------------------------------------------
//
// Both sides get byte-identical `state.json` under their own
// HERDR_PLUGIN_STATE_DIR. Fixed task/run ids keep outputs
// distinguishable; computed past occurrences make missed/fire paths
// deterministic. The session key is `hostname + " " + canonical(sock)`.

const SEED = {
  skipTask: "task_00000000-0000-4000-8000-0000000000a1",
  runOnceTask: "task_00000000-0000-4000-8000-0000000000a2",
  histTask: "task_00000000-0000-4000-8000-0000000000a3",
  histRun: "run_seeded_history_1",
};

// Seeded occurrence instants — computed ONCE and shared between the
// state.json seed and literal `fire --scheduled-for` args (`once`
// occurrences must match run_at to the millisecond).
const SEED_NOW = Date.now();
const SEED_SKIP_AT = SEED_NOW - 2 * 3_600_000;
const SEED_RUNONCE_AT = SEED_NOW - 90 * 60_000;
const SEED_HIST_AT = SEED_NOW - 150 * 60_000;
const SEED_ISO = (ms: number) => new Date(ms).toISOString();

// Session keys legitimately DIFFER per runtime on macOS: TS
// `sessionKeyFor` does `realpathSync(socket)` which fails on socket
// inodes under Bun → falls back to `path.resolve` (unresolved `/var`
// path), while Rust `canonicalize` resolves to `/private/var/...`.
// State is per-side anyway, so each side's seed uses its own key.
function tsSessionKey(sockPath: string): string {
  let canonical = sockPath;
  try {
    canonical = realpathSync(sockPath);
  } catch {
    canonical = path.resolve(sockPath);
  }
  return `${hostname()} ${canonical}`;
}

function rsSessionKey(sockPath: string): string {
  // std::fs::canonicalize resolves every symlink in the path; the
  // socket node itself is never a symlink, so realpath(dir)+base is
  // equivalent (and realpathSync works on the directory).
  const canon = path.join(realpathSync(path.dirname(sockPath)), path.basename(sockPath));
  return `${hostname()} ${canon}`;
}

function seedStateJson(sessionKey: string): string {
  const now = SEED_NOW;
  const iso = SEED_ISO;
  const taskBase = {
    contract: "herdr-plugins.automations/v1",
    enabled: true,
    created_by: "seed",
    disabled_at: null,
    run_count: 0,
    last_run_at: null,
  };
  const registry = {
    tasks: {
      // once, misfire skip, occurrence 2h ago → tick/reconcile
      // materialize a `missed` run; fire on it declines late (skip).
      [SEED.skipTask]: {
        ...taskBase,
        task_id: SEED.skipTask,
        name: "seed-skip",
        prompt: "seeded skip prompt",
        schedule: { type: "once", run_at: iso(SEED_SKIP_AT) },
        misfire: "skip",
        destination: { kind: "pane", pane_id: "pane-1" },
        created_at: iso(now - 3 * 3_600_000),
        updated_at: iso(now - 3 * 3_600_000),
        enabled_at: iso(now - 3 * 3_600_000),
        schedule_anchor_at: iso(now - 3 * 3_600_000),
      },
      // once, misfire run_once, occurrence 90min ago → tick catch-up
      // delivers it through the launch path.
      [SEED.runOnceTask]: {
        ...taskBase,
        task_id: SEED.runOnceTask,
        name: "seed-runonce",
        prompt: "seeded run_once prompt",
        schedule: { type: "once", run_at: iso(SEED_RUNONCE_AT) },
        misfire: "run_once",
        destination: {
          kind: "launch",
          surface: { new_workspace: true },
          agent: "claude",
        },
        created_at: iso(now - 3 * 3_600_000),
        updated_at: iso(now - 3 * 3_600_000),
        enabled_at: iso(now - 3 * 3_600_000),
        schedule_anchor_at: iso(now - 3 * 3_600_000),
      },
      // interval far-future + one delivered run → hook
      // pane.agent_status_changed folds observed status into it.
      [SEED.histTask]: {
        ...taskBase,
        task_id: SEED.histTask,
        name: "seed-history",
        prompt: "seeded history prompt",
        schedule: { type: "interval", every_ms: 2_592_000_000 },
        misfire: "skip",
        destination: { kind: "pane", pane_id: "pane-1" },
        created_at: iso(now - 3 * 3_600_000),
        updated_at: iso(now - 3 * 3_600_000),
        enabled_at: iso(now - 3 * 3_600_000),
        schedule_anchor_at: iso(now - 3 * 3_600_000),
      },
    },
    runs: {
      [SEED.histRun]: {
        contract: "herdr-plugins.automations/v1",
        run_id: SEED.histRun,
        task_id: SEED.histTask,
        trigger: "schedule",
        scheduled_for: iso(SEED_HIST_AT),
        status: "success",
        created_at: iso(SEED_HIST_AT),
        started_at: iso(SEED_HIST_AT + 50),
        finished_at: iso(SEED_HIST_AT + 800),
        destination_snapshot: {
          kind: "pane",
          pane_id: "pane-1",
          agent_status_at_delivery: "working",
        },
        result: {
          summary: "prompt delivered to agent in pane pane-1",
          agent_status: "working",
          agent_status_at: iso(SEED_HIST_AT + 800),
        },
        error: null,
      },
    },
    drivers: {},
    pending_events: [],
    pending_events_dropped: 0,
  };
  return JSON.stringify({ version: 1, sessions: { [sessionKey]: registry } }, null, 2);
}

// Seeded occurrence instants reused as literal `fire --scheduled-for`
// args — identical strings for both sides.
const SEED_TIMES = {
  skipOccurrence: SEED_ISO(SEED_SKIP_AT),
  runOnceOccurrence: SEED_ISO(SEED_RUNONCE_AT),
};

// --- runners ---------------------------------------------------------------

interface RunResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

interface Step {
  /** argv for the Rust binary (includes the `hook`/`tui` subcommand) */
  rs: string[];
  /** argv for the TS entry script (defaults to rs argv on cli.ts) */
  ts?: string[] | undefined;
  /** TS entry script (default cli.ts; hook/tui have own entry files) */
  tsScript?: "cli" | "hook" | "tui";
  /** extra env merged into both sides (placeholders resolved per side) */
  env?: Record<string, string>;
  /** env keys removed for this step on both sides */
  envUnset?: string[];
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
  const script = step.tsScript === "hook" ? tsHook : step.tsScript === "tui" ? tsTui : tsCli;
  const argv = step.ts ?? step.rs;
  return runProc(["bun", script, ...argv], env, cwd);
}
function runRust(step: Step, env: Record<string, string>, cwd: string): Promise<RunResult> {
  return runProc([rustBin, ...step.rs], env, cwd);
}

interface SideDirs {
  stateDir: string;
  xdgDir: string;
  homeDir: string;
  sockDir: string;
  cwd: string;
}

function freshDirs(tag: string): SideDirs {
  const dir = mkdtempSync(path.join(tmpdir(), `automations-diff-${tag}-`));
  return {
    stateDir: path.join(dir, "state"),
    xdgDir: path.join(dir, "xdg"),
    homeDir: path.join(dir, "home"),
    sockDir: path.join(dir, "sock"),
    cwd: path.join(dir, "cwd"),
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
function scrubPathsInit(dirs: SideDirs[], fakes: FakeHerdr[], extras: string[]) {
  const candidates = [
    tsRoot,
    safeRealpath(tsRoot),
    tsCli,
    tsHook,
    tsTui,
    rustBin,
    safeRealpath(rustBin),
    ...dirs.flatMap((d) => [
      d.stateDir,
      d.xdgDir,
      d.homeDir,
      d.sockDir,
      d.cwd,
      path.join(d.xdgDir, "herdr"),
    ]),
    ...fakes.flatMap((f) => [path.dirname(f.socketPath), f.xdgHome, path.join(f.xdgHome, "herdr")]),
    ...extras,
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
      // Usage/help/hint strings name the invocation differently per runtime.
      .split("bun run src/cli.ts")
      .join("automations")
      .split("bun run src/hook.ts")
      .join("automations hook")
      .split("bun run src/tui.ts")
      .join("automations tui")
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
      // JSON parse diagnostics differ per runtime.
      .replace(/is not valid JSON: .*/g, "is not valid JSON: <json-err>")
      .replace(/Unexpected token.*$/g, "<json-err>")
      // `pid N` inside driver detail strings is process-specific.
      .replace(/\bpid \d+\b/g, "pid <pid>")
      // Cooldown-decline messages embed the wall-clock delta between
      // the hook mark's received_at and the fire anchor — inherently
      // run-dependent, not a contract value.
      .replace(/is \d+ms after the last fire/g, "is <ms>ms after the last fire")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;

// Timestamp classification is per-comparison, not global: a literal
// that appears on BOTH sides (seeded schedule instants, `fire
// --scheduled-for` args, occurrence_key payloads) is a deterministic
// contract value and keeps a distinct `<ts><n>` label so cross-
// references stay comparable; a literal seen on only one side is a
// volatile `now()` sample (created_at/started_at/finished_at/…), whose
// distinct-count depends on runtime speed and would renumber every
// later label. Volatile samples flatten to `<ts>`.
let sharedTs = new Set<string>();
const sharedTsLabels = new Map<string, string>();
function sharedTsLabel(value: string): string {
  let label = sharedTsLabels.get(value);
  if (label === undefined) {
    label = `<ts><${sharedTsLabels.size + 1}>`;
    sharedTsLabels.set(value, label);
  }
  return label;
}
const TASK_ID_RE = /\btask_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g;
const RUN_ID_RE = /\brun_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g;
const AUTO_NAME_RE = /\bauto-[0-9a-f]{20}\b/g;

/**
 * Per-side sequential normalizer: every distinct volatile token maps
 * to a stable `<kind><n>>` placeholder in first-appearance order, so
 * cross-references (run.task_id, occurrence_key, prompt text) stay
 * consistent within a side while remaining comparable across sides.
 */
type SideNormalizer = (value: unknown, key?: string) => unknown;

function makeNormalizer(): SideNormalizer {
  const taskMap = new Map<string, string>();
  const runMap = new Map<string, string>();
  const autoMap = new Map<string, string>();
  const mapId = (map: Map<string, string>, prefix: string, id: string) => {
    let v = map.get(id);
    if (v === undefined) {
      v = `${prefix}<${map.size + 1}>`;
      map.set(id, v);
    }
    return v;
  };
  const normString = (s: string): string => {
    let out = scrubString(s);
    out = out.replace(TASK_ID_RE, (m) => mapId(taskMap, "task_", m));
    out = out.replace(RUN_ID_RE, (m) => mapId(runMap, "run_", m));
    out = out.replace(AUTO_NAME_RE, (m) => mapId(autoMap, "auto-", m));
    out = out.replace(ISO_TS, (m) => (sharedTs.has(m) ? sharedTsLabel(m) : "<ts>"));
    return out;
  };
  const norm = (value: unknown, key?: string): unknown => {
    if (typeof value === "string") {
      // `hook_entrypoint` legitimately changes with the runtime:
      // TS advertises the manifest-invoked `src/hook.ts` file, the
      // native port advertises `./bin/automations` (the post-removal
      // manifest entrypoint). Shape is contract; the value tracks the
      // shipping artifact.
      if (key === "hook_entrypoint") return "<hook-entry>";
      // Transport-failure `kind` is runtime-specific: node leaks the
      // errno name (`ENOENT`, …) while the Rust port reports the
      // generic `pane_open_failed`. Contract kinds are snake_case and
      // untouched (destination.kind, driver.kind, …).
      if (key === "kind" && (/^[A-Z][A-Z0-9_]*$/.test(value) || value === "pane_open_failed")) {
        return "<transport>";
      }
      return normString(value);
    }
    if (typeof value === "number" && key === "pid") return "<pid>";
    if (Array.isArray(value)) return value.map((v) => norm(v));
    if (value !== null && typeof value === "object") {
      const src = value as Record<string, unknown>;
      const keys = Object.keys(src).sort();
      const out: Record<string, unknown> = {};
      for (const k of keys) {
        // Additive capability fields (`build` provenance ADR-0037,
        // `command_metadata` #263) postdate the pinned TS snapshot;
        // covered by dedicated contract tests.
        if (k === "build" || k === "command_metadata") continue;
        out[scrubString(k)] = norm(src[k], k);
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

// --- id harvesting ------------------------------------------------------------
//
// CLI-created task ids (`task_<uuid>`) and run ids (`run_<uuid>`) are
// random per side. Steps reference `{t1}`/`{t2}`…/`{r1}`… placeholders
// resolved per side from ids harvested in first-appearance order
// across every prior step's stdout+stderr+socket calls. Both sides run
// identical steps, so the Nth harvested id is the same logical entity.

const TASK_UUID_RE = /\btask_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g;
const RUN_UUID_RE = /\brun_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g;

interface IdHarvest {
  tasks: string[];
  runs: string[];
  seen: Set<string>;
}

function freshHarvest(): IdHarvest {
  return { tasks: [], runs: [], seen: new Set() };
}

function harvest(h: IdHarvest, text: string): void {
  for (const m of text.matchAll(TASK_UUID_RE)) {
    if (!h.seen.has(m[0])) {
      h.seen.add(m[0]);
      h.tasks.push(m[0]);
    }
  }
  for (const m of text.matchAll(RUN_UUID_RE)) {
    if (!h.seen.has(m[0])) {
      h.seen.add(m[0]);
      h.runs.push(m[0]);
    }
  }
}

function resolveIdPlaceholder(h: IdHarvest, token: string): string | undefined {
  const m = /^(t|r)(\d*)$/.exec(token);
  if (!m) return undefined;
  const n = m[2] === "" ? 0 : Number(m[2]) - 1;
  const list = m[1] === "t" ? h.tasks : h.runs;
  return list[n];
}

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  steps: Step[];
}

const S1 = '{"type":"interval","every_ms":3600000}';
const S2 =
  '{"type":"fixed_time","time_of_day":"09:30","time_zone":"Asia/Tokyo","weekdays":[1,3,5]}';
const S3 = '{"type":"once","run_at":"2030-06-15T12:00:00.000Z"}';
const S4 =
  '{"type":"event","on":"pane.closed","filter":{"pane_id":"pane-1"},"debounce_ms":1000,"cooldown_ms":2000,"max_fires":2}';
const S9 = '{"type":"interval","every_ms":7200000}';
const S10 =
  '{"type":"event","on":"pane.agent_status_changed","filter":{"agent_status":"working"},"cooldown_ms":5000}';
const DEST_PANE1 = '{"kind":"pane","pane_id":"pane-1"}';
const DEST_PANE2 = '{"kind":"pane","pane_id":"pane-2"}';
const DEST_GONE = '{"kind":"pane","pane_id":"pane-gone"}';
const DEST_LAUNCH_WS =
  '{"kind":"launch","surface":{"workspace_id":"ws-1"},"agent":"claude","launch_args":["--verbose"]}';
const DEST_LAUNCH_NEW = '{"kind":"launch","surface":{"new_workspace":true},"agent":"codex"}';
const DEST_LAUNCH_TAB = '{"kind":"launch","surface":{"tab_id":"tab-1"},"agent":"claude"}';
const DEST_HANDOFF =
  '{"kind":"launch","surface":{"new_workspace":true},"agent":"claude","via":"handoff-execute","handoff_record_id":"h-1"}';

function createArgs(
  name: string,
  prompt: string,
  schedule: string,
  dest: string,
  extra: string[] = [],
): string[] {
  return [
    "create",
    "--name",
    name,
    "--prompt",
    prompt,
    "--schedule",
    schedule,
    "--destination",
    dest,
    ...extra,
  ];
}

const TUI_CTX = JSON.stringify({
  workspace_id: "ws-1",
  tab_id: "tab-1",
  focused_pane_id: "pane-1",
  focused_pane: { pane_id: "pane-1", cwd: "{cwd}" },
  cwd: "{cwd}",
});

const HOOK_PANE_CLOSED = JSON.stringify({
  event: "pane.closed",
  data: { type: "pane_closed", pane_id: "pane-1", tab_id: "tab-1", workspace_id: "ws-1" },
});
const HOOK_STATUS_WORKING = JSON.stringify({
  event: "pane.agent_status_changed",
  data: { type: "pane_agent_status_changed", pane_id: "pane-2", agent_status: "working" },
});
const HOOK_STATUS_IDLE = JSON.stringify({
  event: "pane.agent_status_changed",
  data: { type: "pane_agent_status_changed", pane_id: "pane-2", agent_status: "idle" },
});
const HOOK_TAB_CREATED = JSON.stringify({
  event: "tab.created",
  data: { type: "tab_created", tab_id: "tab-9", workspace_id: "ws-1" },
});
const HOOK_BOGUS = "{ this is not json";

function hookStep(envJson: string, event?: string): Step {
  return {
    rs: ["hook"],
    ts: [],
    tsScript: "hook",
    env: {
      HERDR_PLUGIN_EVENT_JSON: envJson,
      ...(event !== undefined ? { HERDR_PLUGIN_EVENT: event } : {}),
    },
  };
}

const SCENARIOS: Scenario[] = [
  {
    name: "usage-errors",
    steps: [
      { rs: [] },
      { rs: ["help"] },
      { rs: ["--help"] },
      { rs: ["-h"] },
      { rs: ["--capability"] },
      { rs: ["bogus"] },
      { rs: ["capability", "extra"] },
      { rs: ["schedule"] },
      { rs: ["schedule", "bogus"] },
      { rs: ["schedule", "status", "extra"] },
      // install/uninstall mutate the real OS scheduler — only the
      // arg-validation path (usage error before any mutation) is safe.
      { rs: ["schedule", "install", "extra"] },
      { rs: ["watch", "extra-arg"] },
      { rs: ["create"] },
      { rs: ["create", "--name", "x"] },
      { rs: ["create", "--name", "x", "--prompt", "p", "--schedule", S1] },
      { rs: ["list", "--bogus"] },
      { rs: ["list", "--limit", "abc"] },
      { rs: ["list", "--limit", "0"] },
      { rs: ["list", "--limit", "-3"] },
      { rs: ["list", "--enabled", "bogus"] },
      { rs: ["list", "extra"] },
      { rs: ["get"] },
      { rs: ["get", "no-such"] },
      { rs: ["get", "no-such", "extra"] },
      { rs: ["update"] },
      { rs: ["update", "no-such"] },
      { rs: ["update", "no-such", "--name", "x"] },
      { rs: ["set-enabled"] },
      { rs: ["set-enabled", "no-such"] },
      { rs: ["set-enabled", "no-such", "true", "extra"] },
      { rs: ["set-enabled", "no-such", "bogus"] },
      { rs: ["delete"] },
      { rs: ["delete", "no-such"] },
      { rs: ["delete", "no-such", "extra"] },
      { rs: ["run-now"] },
      { rs: ["run-now", "no-such"] },
      { rs: ["run-now", "no-such", "extra"] },
      { rs: ["runs", "--status", "bogus"] },
      { rs: ["runs", "extra"] },
      { rs: ["runs", "--limit", "abc"] },
      { rs: ["reconcile", "extra"] },
      { rs: ["fire"] },
      { rs: ["fire", "no-such"] },
      { rs: ["fire", "no-such", "--scheduled-for", SEED_TIMES.skipOccurrence] },
      { rs: ["fire", "no-such", "--scheduled-for", "not-a-date"] },
      { rs: ["tick", "extra"] },
      // Reads never touch the socket; `--session` namespaces the
      // registry (named-session socket → separate, empty registry).
      { rs: ["list"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
      { rs: ["list", "--session", "agents"] },
      { rs: ["get", "no-such"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
      // Mutations preflight transport → honest socket_unavailable.
      { rs: ["tick"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
      { rs: ["run-now", SEED.skipTask], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
      {
        rs: ["fire", SEED.skipTask, "--scheduled-for", SEED_TIMES.skipOccurrence],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    ],
  },
  {
    name: "capability",
    steps: [
      { rs: ["capability"] },
      { rs: ["list"] },
      { rs: ["runs"] },
      { rs: ["runs", "--stored-only"] },
      // Global flags in different positions / combined.
      { rs: ["list", "--socket", "{sock}", "--timeout", "5000"] },
      { rs: ["--socket", "{sock}", "list"] },
      { rs: ["list", "--session", "agents", "--socket", "{sock}"] },
    ],
  },
  {
    name: "create",
    steps: [
      // t1 interval / t2 fixed_time / t3 once(future) / t4 event /
      // t5-t8 launch variants / t9 disabled interval / t10 event status.
      {
        rs: createArgs("interval-task", "do the interval thing", S1, DEST_PANE1, [
          "--misfire",
          "run_once",
          "--created-by",
          "cli",
          "--enabled",
          "true",
        ]),
      },
      { rs: createArgs("fixed-time-task", "weekday mornings", S2, DEST_PANE2) },
      { rs: createArgs("once-task", "future once", S3, DEST_GONE) },
      { rs: createArgs("event-task", "on pane closed", S4, DEST_PANE1) },
      { rs: createArgs("launch-ws", "launch in ws", S1, DEST_LAUNCH_WS) },
      { rs: createArgs("launch-new", "launch new ws", S1, DEST_LAUNCH_NEW) },
      { rs: createArgs("launch-tab", "launch in tab", S1, DEST_LAUNCH_TAB) },
      { rs: createArgs("launch-handoff", "reserved via", S1, DEST_HANDOFF) },
      {
        rs: createArgs("disabled-task", "disabled interval", S9, DEST_PANE1, [
          "--enabled",
          "false",
        ]),
      },
      { rs: createArgs("status-event", "on working", S10, DEST_PANE1) },
      // Validation surface — every rejection must match exactly.
      { rs: createArgs("bad-sched-json", "x", "{not json", DEST_PANE1) },
      { rs: createArgs("bad-sched-type", "x", '{"type":"webhook"}', DEST_PANE1) },
      { rs: createArgs("bad-interval", "x", '{"type":"interval","every_ms":1000}', DEST_PANE1) },
      { rs: createArgs("bad-interval2", "x", '{"type":"interval"}', DEST_PANE1) },
      { rs: createArgs("bad-sched-kind", "x", '{"type":"cron","expr":"* * * * *"}', DEST_PANE1) },
      {
        rs: createArgs("bad-time", "x", '{"type":"fixed_time","time_of_day":"25:00"}', DEST_PANE1),
      },
      {
        rs: createArgs(
          "bad-tz",
          "x",
          '{"type":"fixed_time","time_of_day":"09:30","time_zone":"Mars/Olympus"}',
          DEST_PANE1,
        ),
      },
      {
        rs: createArgs(
          "bad-weekday",
          "x",
          '{"type":"fixed_time","time_of_day":"09:30","weekdays":[9]}',
          DEST_PANE1,
        ),
      },
      {
        rs: createArgs(
          "bad-once-past",
          "x",
          '{"type":"once","run_at":"2020-01-01T00:00:00.000Z"}',
          DEST_PANE1,
        ),
      },
      { rs: createArgs("bad-once-fmt", "x", '{"type":"once","run_at":"tomorrow"}', DEST_PANE1) },
      { rs: createArgs("bad-event-on", "x", '{"type":"event","on":"not.an.event"}', DEST_PANE1) },
      {
        rs: createArgs(
          "bad-event-filter",
          "x",
          '{"type":"event","on":"pane.closed","filter":{"agent_status":"bogus"}}',
          DEST_PANE1,
        ),
      },
      { rs: createArgs("bad-dest-kind", "x", S1, '{"kind":"bogus"}') },
      { rs: createArgs("bad-dest-pane", "x", S1, '{"kind":"pane"}') },
      {
        rs: createArgs(
          "bad-dest-surface",
          "x",
          S1,
          '{"kind":"launch","surface":{},"agent":"claude"}',
        ),
      },
      {
        rs: createArgs(
          "bad-dest-agent",
          "x",
          S1,
          '{"kind":"launch","surface":{"new_workspace":true}}',
        ),
      },
      {
        rs: createArgs(
          "bad-dest-args",
          "x",
          S1,
          '{"kind":"launch","surface":{"new_workspace":true},"agent":"claude","launch_args":"x"}',
        ),
      },
      {
        rs: createArgs(
          "bad-dest-via",
          "x",
          S1,
          '{"kind":"launch","surface":{"new_workspace":true},"agent":"claude","via":"bogus"}',
        ),
      },
      { rs: createArgs("bad-misfire", "x", S1, DEST_PANE1, ["--misfire", "bogus"]) },
      { rs: createArgs("bad-enabled", "x", S1, DEST_PANE1, ["--enabled", "bogus"]) },
      { rs: createArgs("extra-pos", "x", S1, DEST_PANE1, ["positional"]) },
    ],
  },
  {
    name: "read-update",
    steps: [
      { rs: ["list"] },
      { rs: ["list", "--enabled", "true"] },
      { rs: ["list", "--enabled", "false"] },
      { rs: ["list", "--limit", "3"] },
      { rs: ["list", "--limit", "1"] },
      { rs: ["get", "{t1}"] },
      { rs: ["get", "{t5}"] },
      { rs: ["get", SEED.skipTask] },
      { rs: ["get", SEED.histTask] },
      { rs: ["update", "{t1}", "--name", "interval-renamed", "--prompt", "new prompt"] },
      {
        rs: [
          "update",
          "{t1}",
          "--schedule",
          '{"type":"interval","every_ms":1800000}',
          "--misfire",
          "skip",
        ],
      },
      { rs: ["update", "{t2}", "--destination", DEST_PANE1] },
      { rs: ["update", "{t4}", "--schedule", '{"type":"event","on":"tab.closed"}'] },
      { rs: ["update", "{t1}"] },
      { rs: ["update", "{t1}", "--schedule", "{bad"] },
      { rs: ["update", "no-such", "--name", "x"] },
      { rs: ["set-enabled", "{t9}", "true"] },
      { rs: ["set-enabled", "{t1}", "false"] },
      { rs: ["set-enabled", "{t1}", "true"] },
      { rs: ["set-enabled", "{t9}", "false"] },
      { rs: ["list"] },
    ],
  },
  {
    name: "deliver",
    steps: [
      // Pane destination → agent.get + agent.prompt.
      { rs: ["run-now", "{t1}"] },
      // Launch surfaces: workspace_id → tab.create; new_workspace →
      // workspace.create; tab_id → session.snapshot + pane.split.
      { rs: ["run-now", "{t5}"] },
      { rs: ["run-now", "{t6}"] },
      { rs: ["run-now", "{t7}"] },
      // Reserved via → unsupported_destination (failed run, honest).
      { rs: ["run-now", "{t8}"] },
      // pane-gone → agent.get agent_not_found → destination_unavailable.
      { rs: ["run-now", "{t3}"] },
      // Seeded once+run_once → late catch-up still delivers.
      { rs: ["run-now", SEED.runOnceTask] },
      // run-now on disabled task → error surface.
      { rs: ["run-now", "{t9}"] },
      { rs: ["runs"] },
      { rs: ["runs", "--task", "{t1}"] },
      { rs: ["runs", "--task", SEED.histTask] },
      { rs: ["runs", "--status", "success"] },
      { rs: ["runs", "--status", "failed"] },
      { rs: ["runs", "--status", "missed"] },
      { rs: ["runs", "--limit", "2"] },
      { rs: ["runs", "--stored-only"] },
      // Seeded once+skip occurrence: late → skipped run, dedup flag.
      {
        rs: ["fire", SEED.skipTask, "--scheduled-for", SEED_TIMES.skipOccurrence],
      },
      // Same fire again → existing run deduplicated.
      {
        rs: ["fire", SEED.skipTask, "--scheduled-for", SEED_TIMES.skipOccurrence],
      },
      // Seeded run_once occurrence via fire → delivers (run_once
      // ignores lateness).
      {
        rs: ["fire", SEED.runOnceTask, "--scheduled-for", SEED_TIMES.runOnceOccurrence],
      },
      // fire on a CLI-created once task: its run_at is in the future.
      { rs: ["fire", "{t3}", "--scheduled-for", "2030-06-15T12:00:00.000Z"] },
      // Non-occurrence instant for an interval task.
      { rs: ["fire", "{t1}", "--scheduled-for", "2020-01-01T00:00:00.000Z"] },
      { rs: ["fire", "{t1}", "--scheduled-for", "not-a-date"] },
      { rs: ["runs", "--task", SEED.skipTask] },
      { rs: ["runs", "--task", SEED.runOnceTask] },
    ],
  },
  {
    name: "tick-reconcile",
    steps: [
      // First tick: seed-skip occurrence → missed; seed-runonce may
      // already be resolved by the earlier fire/run-now (dedup decides);
      // event marks not yet recorded.
      { rs: ["tick"] },
      { rs: ["reconcile"] },
      { rs: ["reconcile", "--task", SEED.skipTask] },
      { rs: ["reconcile", "--task", "{t1}"] },
      { rs: ["runs", "--task", SEED.skipTask] },
      { rs: ["runs", "--task", SEED.runOnceTask] },
      { rs: ["list"] },
      { rs: ["tick"] },
    ],
  },
  {
    name: "schedule",
    steps: [
      // status is read-only (launchctl print); install/uninstall mutate
      // the real OS scheduler and are intentionally not exercised.
      { rs: ["schedule", "status"] },
      { rs: ["schedule", "status"] },
      { rs: ["list"] },
      { rs: ["get", "{t1}"] },
    ],
  },
];

const DELETE_SCENARIO: Scenario = {
  name: "delete",
  steps: [
    { rs: ["delete", "{t10}"] },
    { rs: ["get", "{t10}"] },
    { rs: ["delete", "{t10}"] },
    { rs: ["delete", "no-such"] },
    { rs: ["delete", SEED.histTask] },
    { rs: ["runs", "--task", SEED.histTask] },
    { rs: ["list"] },
  ],
};

// --- imperative scenarios -----------------------------------------------------
//
// The hook→tick chain needs fake agent flips BETWEEN steps, so it runs
// outside the declarative list. Both fakes are flipped identically.

type Flip = "pane-2:idle" | "pane-2:working";

async function runEventScenario(): Promise<void> {
  const sc = "events";
  const steps: Array<{ step: Step; before?: Flip }> = [
    // pane.closed mark → event task t4 fires on next tick (pane-1 dest).
    { step: hookStep(HOOK_PANE_CLOSED, "pane.closed") },
    { step: { rs: ["tick"] } },
    { step: { rs: ["runs", "--task", "{t4}"] } },
    // Second pane.closed inside cooldown → suppressed/dedup path.
    { step: hookStep(HOOK_PANE_CLOSED, "pane.closed") },
    { step: { rs: ["tick"] } },
    // agent_status_changed on pane-2: t10 filter agent_status=working.
    // Seeded history run targets pane-1 — flip pane-2's status via the
    // fake so observe_run_agent_status sees the transition... actually
    // the fold keys off the EVENT's pane_id+status, not the fake.
    { step: hookStep(HOOK_STATUS_WORKING, "pane.agent_status_changed") },
    { step: hookStep(HOOK_STATUS_IDLE, "pane.agent_status_changed"), before: "pane-2:idle" },
    { step: { rs: ["tick"] } },
    { step: { rs: ["runs", "--task", "{t10}"] } },
    { step: { rs: ["runs", "--task", SEED.histTask] } },
    // tab.created mark — no event task subscribes → pending stays.
    { step: hookStep(HOOK_TAB_CREATED, "tab.created") },
    { step: { rs: ["tick"] } },
    // Robustness: bad JSON, missing env, unknown event name, snake_case
    // envelope normalization, unreachable session key resolution.
    { step: hookStep(HOOK_BOGUS, "pane.closed") },
    { step: { rs: ["hook"], ts: [], tsScript: "hook" } },
    {
      step: hookStep(
        JSON.stringify({ event: "workspace_created", data: { pane_id: "pane-1" } }),
        "workspace.created",
      ),
    },
    {
      step: {
        ...hookStep(HOOK_PANE_CLOSED, "pane.closed"),
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    },
    { step: { rs: ["tick"] } },
    { step: { rs: ["runs"] } },
  ];
  for (const [i, s] of steps.entries()) {
    const step: Step = { ...s.step };
    const beforeFn =
      s.before === undefined
        ? undefined
        : (fs: FakeHerdr[]) => {
            const [pane, status] = (s.before ?? "").split(":");
            for (const f of fs) {
              if (pane !== undefined && status !== undefined) {
                f.setAgentStatus(pane, status);
              }
            }
          };
    await runStep(sc, i, step, beforeFn);
  }
}

async function runTuiScenario(): Promise<void> {
  const sc = "tui";
  // TS entry is src/tui.ts which takes <open|main|help> directly — the
  // `tui` subcommand exists only on the Rust binary, so `ts` argv drops it.
  const tui = (sub: string, extra?: Partial<Step>): Step => ({
    rs: ["tui", ...(sub === "" ? [] : [sub])],
    ts: sub === "" ? [] : [sub],
    tsScript: "tui",
    ...extra,
  });
  const steps: Step[] = [
    // Non-TTY stdin → plain-text read-only list (never a fake UI).
    tui(""),
    tui("main"),
    tui("--help"),
    tui("-h"),
    tui("help"),
    tui("bogus"),
    // `open` pins context → plugin.pane.open (recorded socket call).
    tui("open", { env: { HERDR_PLUGIN_CONTEXT_JSON: TUI_CTX } }),
    // Explicit HERDR_TUI_* pins win over context JSON.
    tui("open", {
      env: {
        HERDR_PLUGIN_CONTEXT_JSON: TUI_CTX,
        HERDR_TUI_WORKSPACE_ID: "ws-9",
        HERDR_TUI_TAB_ID: "tab-9",
        HERDR_TUI_PANE_ID: "pane-9",
        HERDR_TUI_CWD: "{cwd}",
      },
    }),
    // Unreachable explicit socket → transport error, honest failure.
    tui("open", { env: { HERDR_SOCKET_PATH: "{missingSock}" } }),
    // No explicit socket → derived default socket under XDG (the fake
    // serves it) — resolution fallback parity.
    tui("open", { envUnset: ["HERDR_SOCKET_PATH"] }),
    // main with unreachable socket → plain-list CLI fails honestly.
    tui("main", { env: { HERDR_SOCKET_PATH: "{missingSock}" } }),
  ];
  for (const [i, step] of steps.entries()) {
    await runStep(sc, i, step);
  }
}

// --- runner -----------------------------------------------------------------

const tsDirs = freshDirs("ts");
const rsDirs = freshDirs("rs");
for (const d of [tsDirs, rsDirs]) {
  for (const sub of [d.stateDir, d.xdgDir, d.homeDir, d.sockDir, d.cwd]) {
    mkdirSync(sub, { recursive: true });
  }
}
const missingSock = path.join(work, "no-such-herdr.sock");
const tsFake = await makeFakeHerdr(tsDirs.sockDir, tsDirs.homeDir);
const rsFake = await makeFakeHerdr(rsDirs.sockDir, rsDirs.homeDir);
const fakes = [tsFake, rsFake];
// Seed identical state.json on both sides (session key derives from
// each side's own canonical socket path).
writeFileSync(
  path.join(tsDirs.stateDir, "state.json"),
  seedStateJson(tsSessionKey(tsFake.socketPath)),
);
writeFileSync(
  path.join(rsDirs.stateDir, "state.json"),
  seedStateJson(rsSessionKey(rsFake.socketPath)),
);
scrubPathsInit([tsDirs, rsDirs], fakes, [missingSock]);

const tsIds = freshHarvest();
const rsIds = freshHarvest();
const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();

function sideEnv(dirs: SideDirs, fake: FakeHerdr): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    XDG_CONFIG_HOME: dirs.xdgDir,
    XDG_STATE_HOME: path.join(dirs.xdgDir, "state"),
    HOME: dirs.homeDir,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
  });
}

function resolvePlaceholders(
  value: string,
  fake: FakeHerdr,
  dirs: SideDirs,
  harvest: IdHarvest,
): string {
  let out = value
    .replaceAll("{sock}", fake.socketPath)
    .replaceAll("{missingSock}", missingSock)
    .replaceAll("{cwd}", dirs.cwd);
  out = out.replace(/\{(t\d*|r\d*)\}/g, (whole, token) => {
    const resolved = resolveIdPlaceholder(harvest, token);
    return resolved ?? whole;
  });
  return out;
}

function applyStepEnv(
  base: Record<string, string>,
  step: Step,
  fake: FakeHerdr,
  dirs: SideDirs,
  harvest: IdHarvest,
): Record<string, string> {
  const env = { ...base };
  for (const key of step.envUnset ?? []) delete env[key];
  if (step.env) {
    for (const [k, v] of Object.entries(step.env)) {
      env[k] = resolvePlaceholders(v, fake, dirs, harvest);
    }
  }
  return env;
}

function resolveArgs(
  argv: string[],
  fake: FakeHerdr,
  dirs: SideDirs,
  harvest: IdHarvest,
): string[] {
  return argv.map((a) => resolvePlaceholders(a, fake, dirs, harvest));
}

let failures = 0;
let comparisons = 0;

async function runStep(
  scName: string,
  index: number,
  step: Step,
  before?: (fakes: FakeHerdr[]) => void,
): Promise<void> {
  before?.(fakes);
  const tsStep: Step = {
    ...step,
    rs: resolveArgs(step.rs, tsFake, tsDirs, tsIds),
    ts: step.ts ? resolveArgs(step.ts, tsFake, tsDirs, tsIds) : undefined,
  };
  const rsStep: Step = {
    ...step,
    rs: resolveArgs(step.rs, rsFake, rsDirs, rsIds),
    ts: step.ts ? resolveArgs(step.ts, rsFake, rsDirs, rsIds) : undefined,
  };
  const tsCallsBefore = tsFake.calls.length;
  const rsCallsBefore = rsFake.calls.length;
  const [ts, rs] = await Promise.all([
    runTs(tsStep, applyStepEnv(sideEnv(tsDirs, tsFake), tsStep, tsFake, tsDirs, tsIds), tsDirs.cwd),
    runRust(
      rsStep,
      applyStepEnv(sideEnv(rsDirs, rsFake), rsStep, rsFake, rsDirs, rsIds),
      rsDirs.cwd,
    ),
  ]);
  const tsCalls = tsFake.calls.slice(tsCallsBefore);
  const rsCalls = rsFake.calls.slice(rsCallsBefore);
  // Harvest newly-seen ids from BOTH sides' outputs and socket calls
  // (order of first appearance is identical by construction).
  for (const [h, text] of [
    [tsIds, `${ts.stdout}\n${ts.stderr}\n${JSON.stringify(tsCalls)}`],
    [rsIds, `${rs.stdout}\n${rs.stderr}\n${JSON.stringify(rsCalls)}`],
  ] as const) {
    harvest(h, text);
  }

  // Classify ISO timestamps for this comparison: literals present on
  // both sides are deterministic contract values (stable labels);
  // single-side literals are volatile now() samples (flat <ts>).
  const tsTs = new Set(ts.stdout.match(ISO_TS) ?? []);
  for (const m of ts.stderr.match(ISO_TS) ?? []) tsTs.add(m);
  for (const m of JSON.stringify(tsCalls).match(ISO_TS) ?? []) tsTs.add(m);
  const rsTs = new Set(rs.stdout.match(ISO_TS) ?? []);
  for (const m of rs.stderr.match(ISO_TS) ?? []) rsTs.add(m);
  for (const m of JSON.stringify(rsCalls).match(ISO_TS) ?? []) rsTs.add(m);
  sharedTs = new Set([...tsTs].filter((m) => rsTs.has(m)));

  comparisons += 1;
  const label = `${scName}#${index + 1} ${step.rs.join(" ")}`;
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
    for (let li = 0; li < max && shown < 30; li += 1) {
      if (tsLines[li] !== rsLines[li]) {
        console.log(`  ts| ${tsLines[li] ?? ""}`);
        console.log(`  rs| ${rsLines[li] ?? ""}`);
        shown += 1;
      }
    }
    if (shown === 30) console.log("  … (truncated)");
  }
}

async function runScenario(sc: Scenario): Promise<void> {
  for (const [i, step] of sc.steps.entries()) {
    await runStep(sc.name, i, step);
  }
}

try {
  for (const sc of SCENARIOS) {
    await runScenario(sc);
  }
  await runEventScenario();
  await runTuiScenario();
  await runScenario(DELETE_SCENARIO);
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
