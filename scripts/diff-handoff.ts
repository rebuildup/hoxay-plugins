/**
 * TS↔Rust output-parity diff harness for rebuildup.handoff
 * (Issue #330).
 *
 * Modeled on scripts/diff-automations.ts (#329) / diff-checkpoints.ts
 * (#328). The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/handoff` + `packages` at the pinned
 * pre-removal commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/handoff/src/cli.ts` / `src/tui.ts` and the shipped
 * `plugins/handoff/bin/handoff` against IDENTICAL fixtures:
 *
 *   - per-side `HERDR_PLUGIN_STATE_DIR` seeded with a deterministic
 *     `state.json` (fixed `ho-seed-*` record ids covering pending /
 *     ready / delivered / done / failed / stale-session / lineage
 *     child states, each carrying the per-side session key),
 *   - per-side fake herdr sockets serving session.snapshot /
 *     agent.get / agent.prompt / agent.wait / agent.start /
 *     workspace.create / tab.create / pane.split / worktree.create;
 *     every call is recorded for comparison,
 *   - per-side fixture OWNER plugins (conversations + checkpoints)
 *     discovered through the real sibling-plugin resolution path:
 *     `HERDR_PLUGIN_ROOT=<side>/plugroot/handoff` makes BOTH runtimes
 *     resolve `<side>/plugroot/{conversations,checkpoints}` whose
 *     `src/cli.ts` prints canned `sessions --offline` /
 *     `list --limit 1000` JSON — identical owner answers per side,
 *   - per-side fake `herdr` CLI on `HERDR_BIN_PATH` answering
 *     `machine list --json` and `--machine <id> ...` bridge calls
 *     with deterministic envelopes (remote-probe / execute --remote).
 *
 * Every step's stdout AND stderr (exit code included) plus the fake
 * socket calls recorded during the step are compared after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile values: ISO timestamps, `ho-<base36>-<hex>`
 *     ids (sequential per-side placeholders preserve cross-references),
 *     tmp paths, runtime transport text.
 *
 * Dynamic ids: CLI-created handoff ids are random per side, so steps
 * reference `{h1}`/`{h2}`… placeholders resolved per side from ids
 * harvested (in first-appearance order) out of every prior step's
 * stdout+stderr+socket calls. Seeded `ho-seed-*` ids are fixed
 * literals and need no placeholder.
 *
 * Usage:
 *   bun scripts/diff-handoff.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/handoff/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/handoff-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { hostname, tmpdir } from "node:os";
import path from "node:path";
import { handoffBinary } from "../tests/helpers/handoff-bin";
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

// The commit that deleted plugins/handoff/src/cli.ts; its parent
// still has the full TS implementation. While the TS tree is still
// present (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/handoff/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "handoff-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/handoff (TS sources) + packages/* (shared TS deps:
  // herdr-client socket/target/pluginroot, tui for the non-TTY path).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/handoff", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/handoff/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/handoff/src/tui.ts");
const rustBin = handoffBinary();

// --- fixture owner plugins --------------------------------------------------
//
// Sibling-plugin ref resolution (`refs.ts`/`refs.rs`) discovers
// `plugins/{conversations,checkpoints}` next to the handoff plugin
// root and runs their public list CLIs. Both runtimes get IDENTICAL
// fixture plugins: the TS side resolves them at
// `<tsRoot>/plugins/<dir>` (import.meta.dir-relative — HERDR_PLUGIN_ROOT
// is not consulted there), the Rust side resolves them via
// `HERDR_PLUGIN_ROOT=<side>/plugroot/handoff` → `<side>/plugroot/<dir>`.
// Each fixture prints canned JSON, so owner answers are identical per
// side while the full discovery→spawn→parse→compare path is exercised.

const CONVERSATIONS_FIXTURE = `#!/usr/bin/env bun
// Fixture rebuildup.conversations for the handoff parity harness.
const sessions = [
  { key: "claude:sess-alpha" },
  { key: "codex:sess-beta" },
];
process.stdout.write(JSON.stringify({ sessions }) + "\\n");
`;

const CHECKPOINTS_FIXTURE = `#!/usr/bin/env bun
// Fixture rebuildup.checkpoints for the handoff parity harness.
const checkpoints = [{ id: "cp-seed-1" }, { id: "cp-seed-2" }];
process.stdout.write(
  JSON.stringify({ checkpoints, total: checkpoints.length }) + "\\n",
);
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

// TS side: fixtures live next to the extracted plugins/handoff so the
// import.meta.dir-relative sibling lookup finds them.
writeFixturePlugin(
  path.join(tsRoot, "plugins"),
  "conversations",
  "rebuildup.conversations",
  CONVERSATIONS_FIXTURE,
);
writeFixturePlugin(
  path.join(tsRoot, "plugins"),
  "checkpoints",
  "rebuildup.checkpoints",
  CHECKPOINTS_FIXTURE,
);

// Per-side plugroot for the Rust binary: <side>/plugroot/handoff is the
// HERDR_PLUGIN_ROOT; its parent supplies the sibling dirs.
function makePlugRoot(sideDir: string): string {
  const plugroot = path.join(sideDir, "plugroot");
  const handoffDir = path.join(plugroot, "handoff");
  mkdirSync(handoffDir, { recursive: true });
  writeFixturePlugin(
    path.join(plugroot),
    "conversations",
    "rebuildup.conversations",
    CONVERSATIONS_FIXTURE,
  );
  writeFixturePlugin(
    path.join(plugroot),
    "checkpoints",
    "rebuildup.checkpoints",
    CHECKPOINTS_FIXTURE,
  );
  return handoffDir;
}

// --- fake herdr CLI (HERDR_BIN_PATH) ----------------------------------------
//
// remote.ts spawns `herdr machine list --json` and
// `herdr --machine <id> <cli args>`; both runtimes invoke the same
// binary, so one deterministic script per side suffices. It answers
// with the `{result: ...}`/`{error: ...}` envelopes run_remote parses.

const FAKE_HERDR_CLI = `#!/usr/bin/env bun
const args = process.argv.slice(2);
const out = (v) => process.stdout.write(JSON.stringify(v) + "\\n");
const err = (code, message) => out({ error: { code, message } });

const MACHINES = [
  { id: "mach-1", label: "build-box", target: "build@remote", session: "agents", enabled: true },
  { id: "mach-2", label: "disabled-box", target: "off@remote", session: "agents", enabled: false },
];

if (args[0] === "machine" && args[1] === "list") {
  out(MACHINES);
  process.exit(0);
}
if (args[0] === "--machine") {
  const sel = args[1];
  const m = MACHINES.find((x) => x.id === sel || x.label === sel);
  if (!m) { err("machine_not_found", "unknown machine " + sel); process.exit(0); }
  if (!m.enabled) { err("machine_disabled", "machine " + m.id + " is disabled"); process.exit(0); }
  const rest = args.slice(2);
  if (rest[0] === "api" && rest[1] === "snapshot") {
    out({
      result: {
        snapshot: {
          version: "9.9.9-fake",
          protocol: 22,
          session: { name: "agents" },
          panes: [
            { pane_id: "pane-r1", workspace_id: "ws-r1", tab_id: "tab-r1" },
          ],
          agents: {
            "pane-r1": {
              pane_id: "pane-r1",
              workspace_id: "ws-r1",
              tab_id: "tab-r1",
              agent: "claude",
              agent_status: "idle",
              state_change_seq: 3,
              agent_session: { source: "fake", agent: "claude", kind: "id", value: "remote-sess-1" },
              interactive_ready: true,
              launch_pending: false,
            },
          },
        },
      },
    });
    process.exit(0);
  }
  if (rest[0] === "agent" && rest[1] === "start") {
    out({
      result: {
        type: "agent_started",
        agent: {
          pane_id: "pane-r2",
          workspace_id: "ws-r1",
          tab_id: "tab-r1",
          agent: rest[3] ?? "claude",
          agent_status: "idle",
          state_change_seq: 4,
          agent_session: null,
          interactive_ready: true,
          launch_pending: false,
        },
        argv: rest.slice(rest.indexOf("--") + 1),
      },
    });
    process.exit(0);
  }
  if (rest[0] === "agent" && rest[1] === "get") {
    out({
      result: {
        type: "agent_info",
        agent: {
          pane_id: rest[2],
          workspace_id: "ws-r1",
          tab_id: "tab-r1",
          agent: "claude",
          agent_status: "idle",
          state_change_seq: 4,
          agent_session: null,
          interactive_ready: true,
          launch_pending: false,
        },
      },
    });
    process.exit(0);
  }
  if (rest[0] === "workspace" && rest[1] === "create") {
    out({
      result: {
        type: "workspace_created",
        workspace: { workspace_id: "ws-rnew" },
        tab: { tab_id: "tab-rnew", workspace_id: "ws-rnew" },
        root_pane: { pane_id: "pane-rnew", workspace_id: "ws-rnew" },
      },
    });
    process.exit(0);
  }
  if (rest[0] === "tab" && rest[1] === "create") {
    out({
      result: {
        type: "tab_created",
        tab: { tab_id: "tab-rnew2", workspace_id: "ws-r1" },
        root_pane: { pane_id: "pane-rnew2", workspace_id: "ws-r1" },
      },
    });
    process.exit(0);
  }
  if (rest[0] === "agent" && (rest[1] === "prompt" || rest[1] === "wait")) {
    out({ result: { type: "agent_ok", accepted: true } });
    process.exit(0);
  }
  if (rest[0] === "pane" && rest[1] === "close") {
    out({ result: { type: "pane_closed" } });
    process.exit(0);
  }
  out({ result: { type: "ok", args: rest } });
  process.exit(0);
}
out({ error: { code: "usage", message: "fake herdr: unrecognized argv " + args.join(" ") } });
`;

function writeFakeHerdrCli(dir: string): string {
  mkdirSync(dir, { recursive: true });
  const p = path.join(dir, "fake-herdr");
  writeFileSync(p, FAKE_HERDR_CLI);
  chmodSync(p, 0o755);
  return p;
}

// --- fake herdr sockets -----------------------------------------------------

interface FakeCall {
  method: string;
  params: unknown;
}

interface FakeHerdr {
  socketPath: string;
  calls: FakeCall[];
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
    cwd: "/fixture/cwd",
  };
}

async function makeFakeHerdr(sockDir: string): Promise<FakeHerdr> {
  const calls: FakeCall[] = [];
  const socketPath = path.join(sockDir, "herdr.sock");
  mkdirSync(sockDir, { recursive: true });

  const panes = [
    { pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1" },
    { pane_id: "pane-2", workspace_id: "ws-1", tab_id: "tab-1" },
    { pane_id: "pane-3", workspace_id: "ws-1", tab_id: "tab-2" },
    { pane_id: "pane-4", workspace_id: "ws-2", tab_id: "tab-3" },
    // pane-5 deliberately has NO agent entry — the only pane eligible
    // for existing_pane reuse (requireUsablePane rejects busy panes).
    { pane_id: "pane-5", workspace_id: "ws-2", tab_id: "tab-3" },
  ];
  const agents = new Map<string, { status: string }>([
    ["pane-1", { status: "idle" }],
    ["pane-2", { status: "idle" }],
    ["pane-3", { status: "working" }],
    ["pane-4", { status: "idle" }],
  ]);

  const findAgent = (target: string) => {
    if (agents.has(target)) {
      const p = panes.find((x) => x.pane_id === target);
      return agentRecord(
        target,
        p?.workspace_id ?? "ws-1",
        p?.tab_id ?? "tab-1",
        agents.get(target)?.status ?? "idle",
      );
    }
    if (target.startsWith("pane-new-") || target.startsWith("pane-r")) {
      return agentRecord(target, "ws-1", "tab-new-1", "idle");
    }
    return undefined;
  };

  const snapshotPayload = () => ({
    snapshot: {
      session: { name: "agents" },
      workspaces: [
        { workspace_id: "ws-1", title: "ws" },
        { workspace_id: "ws-2", title: "ws2" },
      ],
      tabs: [
        { tab_id: "tab-1", workspace_id: "ws-1" },
        { tab_id: "tab-2", workspace_id: "ws-1" },
        { tab_id: "tab-3", workspace_id: "ws-2" },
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
          return { error: rpcError("agent_not_found", `no agent for target: ${params.target}`) };
        }
        return { result: { type: "agent_info", agent } };
      }
      case "agent.prompt": {
        const agent = findAgent(String(params.target ?? ""));
        if (agent?.agent_status === "blocked") {
          return { error: rpcError("agent_blocked", "agent is blocked") };
        }
        return {
          result: { type: "agent_prompted", target: params.target, accepted: true },
        };
      }
      case "agent.wait":
        return { result: { type: "agent_waited", agent_status: "idle" } };
      case "agent.start":
        return {
          result: {
            type: "agent_started",
            agent: agentRecord("pane-new-9", "ws-1", "tab-new-1", "idle"),
            argv: params.args ?? [],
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
      case "tab.create": {
        const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
        return {
          result: {
            type: "tab_created",
            tab: { tab_id: "tab-new-2", workspace_id: ws },
            root_pane: { pane_id: "pane-new-2", workspace_id: ws },
          },
        };
      }
      case "pane.split": {
        const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
        return {
          result: {
            type: "pane_split",
            pane: { pane_id: "pane-new-3", workspace_id: ws },
          },
        };
      }
      case "worktree.create":
        return {
          result: {
            type: "worktree_created",
            worktree: {
              path: "/fixture/wt-1",
              branch: "handoff/wt-1",
              is_linked_worktree: true,
            },
            workspace: { workspace_id: "ws-wt-1" },
            tab: { tab_id: "tab-wt-1", workspace_id: "ws-wt-1" },
            root_pane: { pane_id: "pane-wt-1", workspace_id: "ws-wt-1" },
          },
        };
      case "pane.close":
        return { result: { type: "pane_closed", pane_id: params.pane_id } };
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
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}

// --- seeded state ------------------------------------------------------------

function sessionKeyFor(sockPath: string): string {
  // Both runtimes canonicalize identically post-#321: realpath the
  // parent dir (socket inodes can't be realpath'd) + basename.
  const canon = path.join(realpathSync(path.dirname(sockPath)), path.basename(sockPath));
  return `${hostname()} ${canon}`;
}

const SEED_ISO = "2026-01-01T00:00:00.000Z";

function transfer(sessionKey: string, paneId: string, over: Record<string, unknown> = {}) {
  return {
    host: "diff-host",
    herdr_session: "agents",
    session_key: sessionKey,
    workspace_id: "ws-1",
    tab_id: "tab-1",
    pane_id: paneId,
    cwd: "/fixture/cwd",
    provider_kind: "claude",
    agent_session: {
      agent: "claude",
      kind: "session",
      value: "sess-fixture-1",
    },
    state_change_seq: 7,
    ...over,
  };
}

function record(id: string, over: Record<string, unknown>): Record<string, unknown> {
  return {
    contract: "herdr-plugins.handoff/v1",
    id,
    created_at: SEED_ISO,
    updated_at: SEED_ISO,
    status: "pending",
    strategy: "portable_context",
    transfer: transfer("", "pane-1"),
    target: null,
    payload: { refs: [] },
    ...over,
  };
}

function seedStateJson(sessionKey: string): string {
  const execBase = {
    decided_at: SEED_ISO,
    strategy_used: "portable_context",
    provider_kind: "claude",
    decision: "seeded",
    resume_args: null,
    target: null,
    agent: null,
    prompt: null,
    error: null,
    cleaned_up: false,
    observed: null,
  };
  const handoffs: Record<string, unknown> = {
    // pending + rich payload refs (resolved + missing across owners)
    "ho-seed-alpha": record("ho-seed-alpha", {
      transfer: transfer(sessionKey, "pane-1"),
      target: { pane_id: "pane-5", note: "reuse pane-5" },
      payload: {
        refs: [
          {
            kind: "conversation_session",
            plugin: "rebuildup.conversations",
            session_key: "claude:sess-alpha",
          },
          {
            kind: "conversation_session",
            plugin: "rebuildup.conversations",
            session_key: "claude:sess-absent",
          },
          { kind: "checkpoint", plugin: "rebuildup.checkpoints", id: "cp-seed-1" },
          { kind: "checkpoint", plugin: "rebuildup.checkpoints", id: "cp-absent" },
          {
            kind: "handoff_record",
            plugin: "rebuildup.handoff",
            id: "ho-seed-delta",
          },
          {
            kind: "handoff_record",
            plugin: "rebuildup.handoff",
            id: "ho-seed-absent",
          },
          { kind: "external", target: "uri", value: "https://example.com/x" },
          { kind: "external", target: "issue", value: "#42" },
          { kind: "external", target: "path", value: "./notes.md" },
        ],
        excerpt: { text: "seeded excerpt", truncated: false, source: "note" },
        requirements: ["req-one", "req-two"],
      },
    }),
    // ready + execution block → execute --dry-run / real execute
    "ho-seed-beta": record("ho-seed-beta", {
      status: "ready",
      transfer: transfer(sessionKey, "pane-1", { provider_kind: "codex" }),
      target: { workspace_id: "ws-1" },
      execution: {
        ...execBase,
        strategy_used: "native_resume",
        provider_kind: "codex",
        decision: "seeded ready",
        resume_args: ["--resume", "sess-fixture-1"],
      },
    }),
    // delivered with full execution → status detail
    "ho-seed-gamma": record("ho-seed-gamma", {
      status: "delivered",
      strategy: "native_resume",
      transfer: transfer(sessionKey, "pane-1"),
      execution: {
        ...execBase,
        strategy_used: "native_resume",
        decided_at: "2026-01-01T00:01:00.000Z",
        target: {
          pane_id: "pane-new-1",
          workspace_id: "ws-new-1",
          tab_id: "tab-new-1",
          created: true,
        },
        agent: {
          name: "handoff-gamma",
          kind: "claude",
          pane_id: "pane-new-1",
          agent_session: { agent: "claude", kind: "session", value: "sess-gamma" },
          state_change_seq: 9,
          agent_status: "working",
        },
        prompt: { delivered_at: "2026-01-01T00:01:05.000Z", chars: 412, waited: true },
        observed: {
          agent_status: "done",
          pane_present: true,
          checked_at: "2026-01-01T00:02:00.000Z",
        },
      },
    }),
    // done terminal + remote execution info
    "ho-seed-delta": record("ho-seed-delta", {
      status: "done",
      transfer: transfer(sessionKey, "pane-1"),
      execution: {
        ...execBase,
        target: {
          pane_id: "pane-rnew",
          workspace_id: "ws-rnew",
          tab_id: "tab-rnew",
          created: true,
        },
        remote: {
          machine_id: "mach-1",
          label: "build-box",
          target: "build@remote",
          session: "agents",
          enabled: true,
          probed_at: SEED_ISO,
          server_version: "9.9.9-fake",
          protocol: 22,
        },
        bundle: {
          contract: "herdr-plugins.handoff/bundle/v1",
          path: "/state/plugins/rebuildup.handoff/bundles/ho-seed-delta.json",
          refs: 2,
          plugin_state_refs: 1,
          external_refs: 1,
        },
        observed: {
          agent_status: "done",
          pane_present: true,
          checked_at: "2026-01-01T00:03:00.000Z",
        },
      },
    }),
    // failed terminal
    "ho-seed-epsilon": record("ho-seed-epsilon", {
      status: "failed",
      transfer: transfer(sessionKey, "pane-1"),
      execution: {
        ...execBase,
        error: { step: "prompt", message: "agent refused", at: SEED_ISO },
      },
    }),
    // superseded terminal
    "ho-seed-zeta": record("ho-seed-zeta", {
      status: "superseded",
      transfer: transfer(sessionKey, "pane-1"),
    }),
    // lineage child of alpha (subagent_spawn)
    "ho-seed-child": record("ho-seed-child", {
      status: "delivered",
      transfer: transfer(sessionKey, "pane-1"),
      relationship: {
        kind: "subagent_spawn",
        parent_id: "ho-seed-alpha",
        note: "seeded child",
      },
      execution: {
        ...execBase,
        target: {
          pane_id: "pane-new-2",
          workspace_id: "ws-new-1",
          tab_id: "tab-new-2",
          created: true,
        },
        agent: {
          name: "handoff-child",
          kind: "claude",
          pane_id: "pane-new-2",
          agent_session: null,
          state_change_seq: 11,
          agent_status: "idle",
        },
        prompt: { delivered_at: "2026-01-01T00:04:00.000Z", chars: 88, waited: false },
      },
    }),
    // stale: foreign session_key → status reports other_session
    "ho-seed-stale": record("ho-seed-stale", {
      transfer: transfer("deadhost /dead/sock/path", "pane-1"),
    }),
    // manual strategy pending
    "ho-seed-manual": record("ho-seed-manual", {
      strategy: "manual",
      transfer: transfer(sessionKey, "pane-4"),
      payload: {
        refs: [
          {
            kind: "conversation_session",
            plugin: "rebuildup.conversations",
            session_key: "claude:sess-beta",
          },
        ],
      },
    }),
  };
  // Distinct created_at/updated_at per record — list ordering must be
  // deterministic (identical timestamps make tie-breaks runtime-specific).
  let seq = 0;
  for (const value of Object.values(handoffs)) {
    seq += 1;
    const stamp = `2026-01-${String(10 + seq).padStart(2, "0")}T00:00:00.000Z`;
    (value as Record<string, unknown>).created_at = stamp;
    (value as Record<string, unknown>).updated_at = stamp;
  }
  return JSON.stringify({ version: 1, handoffs }, null, 2);
}

// --- runners ---------------------------------------------------------------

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
  /**
   * Skip id harvesting for this step — dry-run outputs echo ephemeral
   * record ids that are never persisted, so they must not become
   * `{hN}` placeholders.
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
  // The TS TUI shells out to `bun run src/cli.ts` relative to the
  // plugin root; run it from there (the Rust port calls cli in-process).
  const runCwd = step.tsScript === "tui" ? path.join(tsRoot, "plugins", "handoff") : cwd;
  // pluginRoot() honors HERDR_PLUGIN_ROOT — point it at the real
  // extracted plugin so `<root>/src/cli.ts` resolves. The shared env
  // value targets the fixture plugroot for Rust sibling resolution.
  const runEnv =
    step.tsScript === "tui"
      ? { ...env, HERDR_PLUGIN_ROOT: path.join(tsRoot, "plugins", "handoff") }
      : env;
  return runProc(["bun", script, ...argv], runEnv, runCwd);
}
function runRust(step: Step, env: Record<string, string>, cwd: string): Promise<RunResult> {
  return runProc([rustBin, ...step.rs], env, cwd);
}

interface SideDirs {
  stateDir: string;
  plugroot: string;
  xdgDir: string;
  homeDir: string;
  sockDir: string;
  herdrCliDir: string;
  cwd: string;
}

function freshDirs(tag: string): SideDirs {
  const dir = mkdtempSync(path.join(tmpdir(), `handoff-diff-${tag}-`));
  return {
    stateDir: path.join(dir, "state"),
    plugroot: "", // filled below (needs the dir to exist first)
    xdgDir: path.join(dir, "xdg"),
    homeDir: path.join(dir, "home"),
    sockDir: path.join(dir, "sock"),
    herdrCliDir: path.join(dir, "bin"),
    cwd: path.join(dir, "cwd"),
  };
}

const fakes: FakeHerdr[] = [];
const tsDirs = freshDirs("ts");
const rsDirs = freshDirs("rs");
tsDirs.plugroot = makePlugRoot(path.join(work, "ts-side"));
rsDirs.plugroot = makePlugRoot(path.join(work, "rs-side"));

// Per-side state seeding happens inside runScenario setup below —
// session keys depend on each side's socket path.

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
    path.join(work, "ts-side"),
    path.join(work, "rs-side"),
    ...[tsDirs, rsDirs].flatMap((d) => [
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
      // Usage/help/hint strings name the invocation differently per runtime.
      .split("bun run src/cli.ts")
      .join("handoff")
      .split("bun run src/tui.ts")
      .join("handoff tui")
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
      // Owner-CLI spawn errors embed the fixture path differently.
      .replace(/plugin CLI timed out after \d+ms/g, "plugin CLI timed out")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;
const HANDOFF_ID_RE = /\bho-[0-9a-z]+-[0-9a-f]{8}\b/g;

/**
 * Per-side sequential normalizer: every distinct volatile token maps
 * to a stable `<kind><n>` placeholder in first-appearance order, so
 * cross-references (record ids, parent_id, payload refs) stay
 * consistent within a side while remaining comparable across sides.
 */
type SideNormalizer = (value: unknown, path?: string) => unknown;

function makeNormalizer(): SideNormalizer {
  const hoMap = new Map<string, string>();
  // Timestamps are versioned per JSON path: each distinct value at a
  // path gets the next version label for that path. Both runtimes call
  // now() independently per field, so whether two timestamps collide
  // within a millisecond is wall-clock noise — a single global counter
  // desynchronizes on that noise. Per-path value versioning preserves
  // the real semantics (a mutated field gets a new version; an
  // unchanged field keeps its label) without depending on it.
  const tsVersions = new Map<string, Map<string, string>>();
  const tsVersionCount = new Map<string, number>();
  const mapHo = (id: string): string => {
    let v = hoMap.get(id);
    if (v === undefined) {
      v = `ho-<${hoMap.size + 1}>`;
      hoMap.set(id, v);
    }
    return v;
  };
  const tsLabel = (path: string, value: string): string => {
    let versions = tsVersions.get(path);
    if (versions === undefined) {
      versions = new Map();
      tsVersions.set(path, versions);
    }
    let label = versions.get(value);
    if (label === undefined) {
      const n = (tsVersionCount.get(path) ?? 0) + 1;
      tsVersionCount.set(path, n);
      label = `<ts:${path}#${n}>`;
      versions.set(value, label);
    }
    return label;
  };
  const normString = (s: string, path: string): string => {
    let out = scrubString(s);
    out = out.replace(HANDOFF_ID_RE, (m) => mapHo(m));
    out = out.replace(ISO_TS, (m) => tsLabel(path, m));
    return out;
  };
  const norm = (value: unknown, path = ""): unknown => {
    if (typeof value === "string") {
      // Transport-failure `kind` is runtime-specific (node errno name vs
      // Rust snake_case). Contract kinds are snake_case and untouched.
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

// --- id harvesting ------------------------------------------------------------

const HO_UUID_RE = /\bho-[0-9a-z]+-[0-9a-f]{8}\b/g;

interface IdHarvest {
  handoffs: string[];
  seen: Set<string>;
}

function freshHarvest(): IdHarvest {
  return { handoffs: [], seen: new Set() };
}

function harvest(h: IdHarvest, text: string): void {
  for (const m of text.matchAll(HO_UUID_RE)) {
    if (m[0].startsWith("ho-seed-")) continue;
    if (!h.seen.has(m[0])) {
      h.seen.add(m[0]);
      h.handoffs.push(m[0]);
    }
  }
}

function resolveIdPlaceholder(h: IdHarvest, token: string): string | undefined {
  const m = /^h(\d*)$/.exec(token);
  if (!m) return undefined;
  const n = m[1] === "" ? 0 : Number(m[1]) - 1;
  return h.handoffs[n];
}

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  steps: Step[];
}

const SCENARIOS: Scenario[] = [
  {
    name: "meta",
    steps: [
      { rs: ["capability"] },
      { rs: ["help"] },
      { rs: ["--help"] },
      { rs: ["bogus-command"] },
      { rs: ["create"] },
      { rs: ["list", "--bogus-flag"] },
    ],
  },
  {
    name: "list-status",
    steps: [
      { rs: ["list"] },
      { rs: ["list", "--status", "pending"] },
      { rs: ["list", "--status", "delivered"] },
      { rs: ["list", "--limit", "2"] },
      { rs: ["status", "ho-seed-alpha"] },
      { rs: ["status", "ho-seed-alpha", "--no-resolve-refs"] },
      { rs: ["status", "ho-seed-alpha", "--no-reconcile", "--no-resolve-refs"] },
      { rs: ["status", "ho-seed-beta"] },
      { rs: ["status", "ho-seed-gamma"] },
      { rs: ["status", "ho-seed-delta"] },
      { rs: ["status", "ho-seed-epsilon"] },
      { rs: ["status", "ho-seed-stale"] },
      { rs: ["status", "ho-seed-child"] },
      { rs: ["status", "ho-seed-manual"] },
      { rs: ["status", "ho-missing"] },
      { rs: ["status"] },
    ],
  },
  {
    name: "create",
    steps: [
      // dry-run with every ref kind + note + requirements
      {
        rs: [
          "create",
          "pane-1",
          "--dry-run",
          "--strategy",
          "checkpoint_ref",
          "--conversation",
          "claude:sess-alpha",
          "--checkpoint",
          "cp-seed-1",
          "--handoff",
          "ho-seed-delta",
          "--external",
          "https://example.com/spec",
          "--external",
          "./local/path",
          "--note",
          "dry-run note body",
          "--requirement",
          "must keep X",
          "--target-pane",
          "pane-3",
          "--provider",
          "claude.openrouter",
        ],
        noHarvest: true,
      },
      // real create → {h1}
      {
        rs: [
          "create",
          "pane-1",
          "--conversation",
          "claude:sess-alpha",
          "--note",
          "real create note",
        ],
      },
      // invalid strategy / missing pane / bad parent combos
      { rs: ["create", "pane-1", "--strategy", "bogus"] },
      { rs: ["create", "pane-absent"] },
      { rs: ["create", "pane-1", "--parent", "ho-seed-alpha"] },
      { rs: ["create", "pane-1", "--relationship", "fork"] },
      { rs: ["create", "pane-1", "--parent", "ho-missing", "--relationship", "fork"] },
      { rs: ["create", "pane-1", "--parent", "ho-seed-alpha", "--relationship", "bogus"] },
      // lineage create against seeded parent
      {
        rs: [
          "create",
          "pane-1",
          "--parent",
          "ho-seed-alpha",
          "--relationship",
          "fork",
          "--link-note",
          "forked line",
          "--note",
          "fork payload",
        ],
      },
      // created record shows up in list/status
      { rs: ["list", "--status", "pending"] },
      { rs: ["status", "{h1}"] },
      { rs: ["status", "{h2}"] },
    ],
  },
  {
    name: "execute",
    steps: [
      // dry-run on the ready record (native_resume path)
      { rs: ["execute", "ho-seed-beta", "--dry-run"] },
      // dry-run forcing portable_context + target pane reuse
      {
        rs: ["execute", "ho-seed-alpha", "--dry-run", "--strategy", "portable_context"],
      },
      // real execute on pending alpha → existing_pane reuse (target.pane_id)
      { rs: ["execute", "ho-seed-alpha"] },
      // execute again → superseded/terminal handling
      { rs: ["execute", "ho-seed-alpha"] },
      // execute missing record / bad flags
      { rs: ["execute", "ho-missing"] },
      { rs: ["execute"] },
      // worktree surface (flag + optional branch)
      {
        rs: ["execute", "{h1}", "--dry-run", "--worktree", "--worktree-branch", "ho/manual"],
      },
      // tab surface via --target-workspace
      {
        rs: ["execute", "{h1}", "--dry-run", "--target-workspace", "ws-2"],
      },
      // workspace surface via --new-workspace + label is not a flag;
      // provider/model/cleanup/wait coverage
      {
        rs: [
          "execute",
          "{h1}",
          "--dry-run",
          "--new-workspace",
          "--provider",
          "claude",
          "--model",
          "opus",
          "--cleanup-on-failure",
          "--wait-ms",
          "5000",
        ],
      },
      // busy-pane refusal: pane-3 runs an agent
      {
        rs: ["execute", "{h1}", "--dry-run", "--target-pane", "pane-3"],
      },
      // agent-less pane reuse plan
      {
        rs: ["execute", "{h1}", "--dry-run", "--target-pane", "pane-5"],
      },
      // conflicting surface flags
      {
        rs: ["execute", "{h1}", "--dry-run", "--target-pane", "pane-5", "--new-workspace"],
      },
      // worktree-branch without --worktree
      {
        rs: ["execute", "{h1}", "--dry-run", "--worktree-branch", "x"],
      },
      // manual strategy is recorded intent only → unsupported_strategy
      { rs: ["execute", "ho-seed-manual", "--dry-run"] },
    ],
  },
  {
    name: "delegate-mergeback",
    steps: [
      // recorded-only delegate
      {
        rs: [
          "delegate",
          "ho-seed-alpha",
          "--no-execute",
          "--task",
          "summarize findings",
          "--checkpoint",
          "cp-seed-2",
        ],
      },
      // dry-run delegate
      {
        rs: ["delegate", "ho-seed-alpha", "--dry-run", "--note", "preview child"],
        noHarvest: true,
      },
      // merge-back dry-run previews record + prompt without persisting
      {
        rs: ["merge-back", "ho-seed-child", "--dry-run", "--note", "preview result"],
        noHarvest: true,
      },
      // real delegate → executes child pipeline
      { rs: ["delegate", "ho-seed-alpha", "--note", "real child"] },
      // merge-back recorded + real against the seeded child
      { rs: ["merge-back", "ho-seed-child", "--no-execute", "--note", "child done"] },
      { rs: ["merge-back", "ho-seed-child", "--note", "reporting back"] },
      // error paths
      { rs: ["delegate", "ho-missing"] },
      { rs: ["delegate", "ho-seed-alpha", "--remote", "mach-1"] },
      { rs: ["merge-back", "ho-seed-alpha"] },
      { rs: ["merge-back", "ho-missing"] },
    ],
  },
  {
    name: "remote",
    steps: [
      { rs: ["remote-probe"] },
      { rs: ["remote-probe", "mach-1"] },
      { rs: ["remote-probe", "build-box"] },
      { rs: ["remote-probe", "mach-2"] },
      { rs: ["remote-probe", "bogus"] },
      { rs: ["remote-probe", "--all"] },
      { rs: ["remote-probe", "mach-1", "--all"] },
      // remote execute: probe + remote transport via fake herdr CLI.
      // {h1} is the pending portable_context record created earlier.
      { rs: ["execute", "{h1}", "--remote", "mach-1", "--dry-run"] },
      { rs: ["execute", "{h1}", "--remote", "mach-1"] },
      // manual strategy is recorded-intent only → unsupported_strategy
      // even though the remote probe succeeds first.
      { rs: ["execute", "ho-seed-manual", "--remote", "mach-1", "--dry-run"] },
      { rs: ["execute", "ho-seed-manual", "--remote", "bogus"] },
      { rs: ["execute", "ho-seed-manual", "--remote", "mach-2"] },
    ],
  },
  {
    name: "resume-info",
    steps: [{ rs: ["resume-info"] }, { rs: ["resume-info", "--provider", "claude"] }],
  },
];

// --- per-side environment -----------------------------------------------------

let tsFake: FakeHerdr;
let rsFake: FakeHerdr;
const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();
const tsIds = freshHarvest();
const rsIds = freshHarvest();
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
  out = out.replace(/\{(h\d*)\}/g, (whole, token) => {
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

async function runStep(scName: string, index: number, step: Step): Promise<void> {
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
    runTs(
      tsStep,
      applyStepEnv(sideEnv(tsDirs, tsFake, tsDirs.plugroot), tsStep, tsFake, tsDirs, tsIds),
      tsDirs.cwd,
    ),
    runRust(
      rsStep,
      applyStepEnv(sideEnv(rsDirs, rsFake, rsDirs.plugroot), rsStep, rsFake, rsDirs, rsIds),
      rsDirs.cwd,
    ),
  ]);
  const tsCalls = tsFake.calls.slice(tsCallsBefore);
  const rsCalls = rsFake.calls.slice(rsCallsBefore);
  if (step.noHarvest !== true) {
    for (const [h, text] of [
      [tsIds, `${ts.stdout}\n${ts.stderr}\n${JSON.stringify(tsCalls)}`],
      [rsIds, `${rs.stdout}\n${rs.stderr}\n${JSON.stringify(rsCalls)}`],
    ] as const) {
      harvest(h, text);
    }
  }

  comparisons += 1;
  const label = `${scName}#${index + 1} ${step.rs.join(" ")}`;
  if (onlyFilter !== undefined && !label.includes(onlyFilter)) {
    comparisons -= 1;
    return;
  }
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

// --- TUI scenario (non-TTY plain-list fallback only) ---------------------------

async function runTuiScenario(): Promise<void> {
  const steps: Step[] = [
    { rs: ["tui", "help"], tsScript: "tui", ts: ["help"] },
    { rs: ["tui", "main"], tsScript: "tui", ts: ["main"] },
    { rs: ["tui", "bogus"], tsScript: "tui", ts: ["bogus"] },
  ];
  for (const [i, step] of steps.entries()) {
    await runStep("tui", i, step);
  }
}

try {
  tsFake = await makeFakeHerdr(tsDirs.sockDir);
  rsFake = await makeFakeHerdr(rsDirs.sockDir);
  fakes.push(tsFake, rsFake);
  missingSock = path.join(work, "missing", "herdr.sock");

  // Seed each side's state.json under its own session key.
  for (const [dirs, fake] of [
    [tsDirs, tsFake],
    [rsDirs, rsFake],
  ] as const) {
    mkdirSync(dirs.stateDir, { recursive: true });
    writeFileSync(
      path.join(dirs.stateDir, "state.json"),
      seedStateJson(sessionKeyFor(fake.socketPath)),
    );
    mkdirSync(dirs.cwd, { recursive: true });
  }
  scrubPathsInit();

  for (const sc of SCENARIOS) {
    for (const [i, step] of sc.steps.entries()) {
      await runStep(sc.name, i, step);
    }
  }
  await runTuiScenario();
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
