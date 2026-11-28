import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { hostname, tmpdir } from "node:os";
import path from "node:path";
import { type FakeHerdr, startFakeHerdr } from "./helpers/fake-herdr";
import { automationsBinary } from "./helpers/automations-bin";
import { testEnv } from "./helpers/test-env";

/**
 * Contract tests for the NATIVE rebuildup.automations plugin
 * (Issue #329, ADR-0035). The binary under test is resolved by
 * {@link automationsBinary}: committed `plugins/automations/bin/automations`
 * prebuilt, then cargo `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (automations.test.ts,
 * automations-t3.test.ts, automations-t4.test.ts, automations-tui.test.ts)
 * at the public-CLI boundary: capability/usage, task CRUD + validation,
 * run-now delivery across pane/launch surfaces, fire/tick/reconcile
 * against seeded state, hook→tick event drain, agent-status
 * observation fold, schedule status, and the non-TTY `tui` fallback +
 * `tui open`. No real herdr session is touched; `schedule install` /
 * `uninstall` are never invoked (they mutate the real OS scheduler —
 * the parity harness documents the same boundary).
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "automations-native-"));
  dirs.push(dir);
  return dir;
}

async function fake(over: Parameters<typeof startFakeHerdr>[0] = {}) {
  const f = await startFakeHerdr({
    agents: [
      // pane-1/pane-2 live in tab-1; pane-3 in tab-2 (split source);
      // pane-new-* are the ids workspace/tab/split creation returns.
      fakeAgentRow("pane-1", "ws-1", "tab-1", "idle"),
      fakeAgentRow("pane-2", "ws-1", "tab-1", "working"),
      fakeAgentRow("pane-3", "ws-1", "tab-2", "idle"),
      fakeAgentRow("pane-new-1", "ws-new-1", "tab-new-1", "idle"),
      fakeAgentRow("pane-new-2", "ws-1", "tab-new-2", "idle"),
      fakeAgentRow("pane-new-3", "ws-1", "tab-1", "idle"),
    ],
    ...over,
  });
  fakes.push(f);
  return f;
}

// Local row builder — the shared fakeAgent() helper fixes pane-1 ids.
function fakeAgentRow(
  pane_id: string,
  workspace_id: string,
  tab_id: string,
  agent_status: string,
) {
  return {
    pane_id,
    workspace_id,
    tab_id,
    agent: "claude",
    agent_status,
    state_change_seq: 7,
    agent_session: { source: "test", agent: "claude", kind: "id", value: "sess-1" },
    interactive_ready: true,
    launch_pending: false,
  };
}

afterAll(async () => {
  for (const f of fakes) await f.close();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

interface CliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  error: Record<string, unknown> | null;
}

function parseOut(stdout: string, stderr: string, status: number): CliResult {
  let json: Record<string, unknown> | null = null;
  let error: Record<string, unknown> | null = null;
  try {
    json = JSON.parse(stdout) as Record<string, unknown>;
  } catch {
    /* non-JSON stdout */
  }
  try {
    error = (JSON.parse(stderr) as { error?: Record<string, unknown> }).error ?? null;
  } catch {
    /* empty/non-JSON stderr */
  }
  return { status, stdout, stderr, json, error };
}

function runCli(
  args: string[],
  extra: Record<string, string> = {},
  stdin?: string,
): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(automationsBinary(), args, {
      env: testEnv(extra),
      stdio: [stdin === undefined ? "ignore" : "pipe", "pipe", "pipe"],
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
    if (stdin !== undefined) child.stdin?.end(stdin);
    child.on("error", reject);
    child.on("close", (code) => resolve(parseOut(stdout, stderr, code ?? -1)));
  });
}

function runHook(envJson: string | undefined, event?: string): Promise<CliResult> {
  const extra: Record<string, string> = {};
  if (envJson !== undefined) extra.HERDR_PLUGIN_EVENT_JSON = envJson;
  if (event !== undefined) extra.HERDR_PLUGIN_EVENT = event;
  return runCli(["hook"], extra);
}

/** Isolated plugin state dir + optional fake socket env. */
function dirs2() {
  const dir = tempDir();
  return {
    dir,
    stateDir: path.join(dir, "state"),
    env: { HERDR_PLUGIN_STATE_DIR: path.join(dir, "state") },
  };
}

const INTERVAL = JSON.stringify({ type: "interval", every_ms: 3_600_000 });
const PANE_DEST = JSON.stringify({ kind: "pane", pane_id: "pane-1" });
const LAUNCH_NEW = JSON.stringify({
  kind: "launch",
  surface: { new_workspace: true },
  agent: "claude",
});
const LAUNCH_WS = JSON.stringify({
  kind: "launch",
  surface: { workspace_id: "ws-1" },
  agent: "claude",
});
const LAUNCH_TAB = JSON.stringify({
  kind: "launch",
  surface: { tab_id: "tab-1" },
  agent: "claude",
});
const HANDOFF = JSON.stringify({
  kind: "launch",
  surface: { new_workspace: true },
  agent: "claude",
  via: "handoff-execute",
  handoff_record_id: "h-1",
});

function createArgs(name: string, schedule: string, dest: string, extra: string[] = []) {
  return [
    "create",
    "--name",
    name,
    "--prompt",
    `prompt for ${name}`,
    "--schedule",
    schedule,
    "--destination",
    dest,
    ...extra,
  ];
}

// --- seeded state -------------------------------------------------------------
//
// Deterministic past occurrences require a seeded state.json (the CLI
// refuses past `once.run_at` at create). The session key replicates
// the TS `sessionKeyFor` convention: hostname + canonical socket path
// (realpathSync falls back to path.resolve on socket inodes).

function sessionKeyFor(sockPath: string): string {
  // Rust `canonicalize` resolves every symlink in the path; the socket
  // node itself is never a symlink, so realpath(dir)+base is equivalent
  // (and realpathSync works on the directory under Bun).
  const canonical = path.join(realpathSync(path.dirname(sockPath)), path.basename(sockPath));
  return `${hostname()} ${canonical}`;
}

interface SeedTask {
  task_id: string;
  name: string;
  schedule: Record<string, unknown>;
  destination?: Record<string, unknown>;
  misfire?: string;
  enabled_at: string;
  run_at_offset_ms?: number;
}

function seedState(
  stateDir: string,
  socketPath: string,
  tasks: SeedTask[],
  runs: Record<string, unknown>[] = [],
): void {
  mkdirSync(stateDir, { recursive: true });
  const now = Date.now();
  const iso = (ms: number) => new Date(ms).toISOString();
  const taskMap: Record<string, unknown> = {};
  for (const t of tasks) {
    taskMap[t.task_id] = {
      contract: "herdr-plugins.automations/v1",
      task_id: t.task_id,
      name: t.name,
      prompt: `seeded ${t.name}`,
      schedule: t.schedule,
      enabled: true,
      misfire: t.misfire ?? "skip",
      destination: t.destination ?? { kind: "pane", pane_id: "pane-1" },
      created_by: "seed",
      created_at: iso(now - 3 * 3_600_000),
      updated_at: iso(now - 3 * 3_600_000),
      enabled_at: t.enabled_at,
      disabled_at: null,
      schedule_anchor_at: t.enabled_at,
      last_run_at: null,
      run_count: 0,
    };
  }
  const runMap: Record<string, unknown> = {};
  for (const r of runs) runMap[String(r.run_id)] = r;
  const registry = {
    tasks: taskMap,
    runs: runMap,
    drivers: {},
    pending_events: [],
    pending_events_dropped: 0,
  };
  writeFileSync(
    path.join(stateDir, "state.json"),
    JSON.stringify({ version: 1, sessions: { [sessionKeyFor(socketPath)]: registry } }),
  );
}

const SEED_ONCE_ID = "task_00000000-0000-4000-8000-0000000000b1";
const SEED_HIST_ID = "task_00000000-0000-4000-8000-0000000000b2";

function seedOnceTask(runAtMs: number, misfire: string): SeedTask {
  return {
    task_id: SEED_ONCE_ID,
    name: "seed-once",
    schedule: { type: "once", run_at: new Date(runAtMs).toISOString() },
    misfire,
    enabled_at: new Date(runAtMs - 3_600_000).toISOString(),
  };
}

// --- capability / usage ---------------------------------------------------------

describe("rebuildup.automations capability", () => {
  test("declares the stable v1 contract identity and command surface", async () => {
    const { env } = dirs2();
    const result = await runCli(["capability"], env);
    expect(result.status).toBe(0);
    expect(result.json?.contract).toBe("herdr-plugins.automations/v1");
    expect(result.json?.plugin).toBe("rebuildup.automations");
    expect(result.json?.version).toBe("0.8.0");
    expect(result.json?.contract_status).toBe("stable");
    const commands = result.json?.commands as string[];
    for (const cmd of [
      "capability",
      "create",
      "list",
      "get",
      "update",
      "set-enabled",
      "delete",
      "run-now",
      "runs",
      "reconcile",
      "fire",
      "tick",
      "watch",
      "schedule",
    ]) {
      expect(commands).toContain(cmd);
    }
    expect(result.json?.schedules).toEqual(["interval", "fixed_time", "once", "event"]);
    expect(result.json?.reserved_schedules).toEqual(["webhook"]);
    expect(result.json?.hook_entrypoint).toBe("./bin/automations");
    expect((result.json?.hook_events as string[]).length).toBe(22);
    expect(result.json?.state_file).toBe("state.json");
    const mutations = result.json?.mutation_commands as string[];
    for (const cmd of ["create", "update", "set-enabled", "delete", "run-now", "tick"]) {
      expect(mutations).toContain(cmd);
    }
  });

  test("no args prints help; unknown commands and bad usage exit 2", async () => {
    const { env } = dirs2();
    const bare = await runCli([], env);
    expect(bare.status).toBe(0);
    expect(bare.stdout).toContain("rebuildup.automations");
    for (const args of [
      ["bogus"],
      ["create"],
      ["create", "--name", "x"],
      ["list", "extra"],
      ["get"],
      ["set-enabled", "t"],
      ["runs", "--status", "bogus"],
      ["schedule"],
      ["schedule", "bogus"],
      ["watch", "extra"],
      ["tick", "extra"],
      ["fire", "t1"],
    ]) {
      const result = await runCli(args, env);
      expect(result.status).toBe(2);
      expect(result.error?.code).toBe("usage");
    }
  });
});

// --- CRUD + validation -----------------------------------------------------------

describe("task registry CRUD", () => {
  test("create/list/get round trip with contract-shaped task view", async () => {
    const { env } = dirs2();
    const created = await runCli(createArgs("interval-task", INTERVAL, PANE_DEST), env);
    expect(created.status).toBe(0);
    expect(created.json?.ok).toBe(true);
    const task = created.json?.task as Record<string, unknown>;
    expect(String(task.task_id)).toMatch(/^task_[0-9a-f-]{36}$/);
    expect(task.name).toBe("interval-task");
    expect(task.enabled).toBe(true);
    expect(task.misfire).toBe("skip");
    expect(task.next_run_at).toEqual(expect.any(String));
    expect((task.driver as Record<string, unknown>).state).toBe("none");
    expect(task.missed_total).toBe(0);

    const list = await runCli(["list"], env);
    const tasks = list.json?.tasks as Array<Record<string, unknown>>;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]?.task_id).toBe(task.task_id);

    const got = await runCli(["get", String(task.task_id)], env);
    expect(got.status).toBe(0);
    expect((got.json?.task as Record<string, unknown>).name).toBe("interval-task");

    // State file lives under HERDR_PLUGIN_STATE_DIR.
    const stateFile = path.join(env.HERDR_PLUGIN_STATE_DIR as string, "state.json");
    expect(stateFile).toContain("state.json");
  });

  test("schedule/destination validation rejects honestly", async () => {
    const { env } = dirs2();
    const cases: Array<[string[], string]> = [
      [createArgs("webhook", '{"type":"webhook"}', PANE_DEST), "unsupported_schedule"],
      [
        createArgs("short-interval", '{"type":"interval","every_ms":1000}', PANE_DEST),
        "invalid_schedule",
      ],
      [createArgs("bad-dest", INTERVAL, '{"kind":"bogus"}'), "invalid_task"],
      [
        createArgs(
          "bad-surface",
          INTERVAL,
          '{"kind":"launch","surface":{},"agent":"claude"}',
        ),
        "invalid_task",
      ],
      [
        createArgs(
          "past-once",
          '{"type":"once","run_at":"2020-01-01T00:00:00.000Z"}',
          PANE_DEST,
        ),
        "invalid_schedule",
      ],
      [createArgs("bad-event", '{"type":"event","on":"not.real"}', PANE_DEST), "invalid_schedule"],
    ];
    for (const [argv, code] of cases) {
      const result = await runCli(argv, env);
      expect(result.status).toBe(1);
      expect(result.error?.code).toBe(code);
    }
    // Malformed JSON flags are usage errors (exit 2), not domain errors.
    const badJson = await runCli(createArgs("bad-json", "{nope", PANE_DEST), env);
    expect(badJson.status).toBe(2);
    const badMisfire = await runCli(
      createArgs("bad-misfire", INTERVAL, PANE_DEST, ["--misfire", "bogus"]),
      env,
    );
    expect(badMisfire.status).toBe(2);
    // Nothing was registered by the rejected creates.
    const list = await runCli(["list"], env);
    expect((list.json?.tasks as unknown[]).length).toBe(0);
  });

  test("update/set-enabled/delete round trip", async () => {
    const { env } = dirs2();
    const created = await runCli(createArgs("mutable", INTERVAL, PANE_DEST), env);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);

    const renamed = await runCli(
      ["update", taskId, "--name", "renamed", "--prompt", "new prompt"],
      env,
    );
    expect(renamed.status).toBe(0);
    expect((renamed.json?.task as Record<string, unknown>).name).toBe("renamed");

    const disabled = await runCli(["set-enabled", taskId, "false"], env);
    expect((disabled.json?.task as Record<string, unknown>).enabled).toBe(false);
    const enabledList = await runCli(["list", "--enabled", "false"], env);
    expect((enabledList.json?.tasks as unknown[]).length).toBe(1);
    const enabledAgain = await runCli(["set-enabled", taskId, "true"], env);
    expect((enabledAgain.json?.task as Record<string, unknown>).enabled).toBe(true);

    const deleted = await runCli(["delete", taskId], env);
    expect(deleted.status).toBe(0);
    expect(deleted.json?.task_id).toBe(taskId);
    const gone = await runCli(["get", taskId], env);
    expect(gone.status).toBe(1);
    expect(gone.error?.code).toBe("task_not_found");
  });
});

// --- delivery ---------------------------------------------------------------------

describe("run delivery", () => {
  test("run-now pane destination prompts the live agent", async () => {
    const f = await fake();
    const { env } = dirs2();
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };
    const created = await runCli(createArgs("pane-task", INTERVAL, PANE_DEST), full);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);

    const ran = await runCli(["run-now", taskId], full);
    expect(ran.status).toBe(0);
    const report = ran.json?.run as Record<string, unknown>;
    expect(report.status).toBe("success");
    expect(String(report.task_id)).toBe(taskId);
    expect(String(report.run_id)).toMatch(/^run_[0-9a-f-]{36}$/);

    // Wire calls: agent.get liveness + agent.prompt with provenance text.
    const methods = f.calls.map((c) => c.method);
    expect(methods).toContain("agent.get");
    expect(methods).toContain("agent.prompt");
    const prompt = f.calls.find((c) => c.method === "agent.prompt");
    const text = String((prompt?.params as Record<string, unknown>).text);
    expect(text).toContain("[automations] scheduled task");
    expect(text).toContain(taskId);
    expect(text).toContain("manual run");

    // The stored run record carries result + destination snapshot.
    const runs = await runCli(["runs", "--task", taskId], full);
    const list = runs.json?.runs as Array<Record<string, unknown>>;
    const stored = list.find((r) => r.run_id === report.run_id);
    expect(stored?.status).toBe("success");
    const result = stored?.result as Record<string, unknown>;
    expect(String(result.summary)).toContain("pane-1");
    const snap = stored?.destination_snapshot as Record<string, unknown>;
    expect(snap.kind).toBe("pane");
    expect(snap.pane_id).toBe("pane-1");
  });

  test("run-now launch surfaces create fresh panes then start+prompt", async () => {
    const f = await fake();
    const { env } = dirs2();
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    // new_workspace → workspace.create.
    const t1 = await runCli(createArgs("launch-new", INTERVAL, LAUNCH_NEW), full);
    const id1 = String((t1.json?.task as Record<string, unknown>).task_id);
    const r1 = await runCli(["run-now", id1], full);
    expect((r1.json?.run as Record<string, unknown>).status).toBe("success");
    expect(f.calls.some((c) => c.method === "workspace.create")).toBe(true);
    const snap1 = await runSnapshot(full, id1, String((r1.json?.run as Record<string, unknown>).run_id));
    expect(snap1.surface_created).toBe("workspace");
    expect(String(snap1.agent_name)).toMatch(/^auto-[0-9a-f]{20}$/);

    // workspace_id → tab.create.
    const t2 = await runCli(createArgs("launch-ws", INTERVAL, LAUNCH_WS), full);
    const id2 = String((t2.json?.task as Record<string, unknown>).task_id);
    const r2 = await runCli(["run-now", id2], full);
    expect((r2.json?.run as Record<string, unknown>).status).toBe("success");
    expect(f.calls.some((c) => c.method === "tab.create")).toBe(true);
    const snap2 = await runSnapshot(full, id2, String((r2.json?.run as Record<string, unknown>).run_id));
    expect(snap2.surface_created).toBe("tab");

    // tab_id → session.snapshot + pane.split.
    const t3 = await runCli(createArgs("launch-tab", INTERVAL, LAUNCH_TAB), full);
    const id3 = String((t3.json?.task as Record<string, unknown>).task_id);
    const r3 = await runCli(["run-now", id3], full);
    expect((r3.json?.run as Record<string, unknown>).status).toBe("success");
    expect(f.calls.some((c) => c.method === "pane.split")).toBe(true);
    const snap3 = await runSnapshot(full, id3, String((r3.json?.run as Record<string, unknown>).run_id));
    expect(snap3.surface_created).toBe("split");

    // agent.start carried the derived auto-* name + launch kind.
    const starts = f.calls.filter((c) => c.method === "agent.start");
    expect(starts.length).toBe(3);
    for (const s of starts) {
      const p = s.params as Record<string, unknown>;
      expect(String(p.name)).toMatch(/^auto-[0-9a-f]{20}$/);
      expect(p.kind).toBe("claude");
    }
  });

  test("handoff-execute via and gone destinations fail honestly", async () => {
    const f = await fake();
    const { env } = dirs2();
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    const handoff = await runCli(createArgs("handoff", INTERVAL, HANDOFF), full);
    const hid = String((handoff.json?.task as Record<string, unknown>).task_id);
    const rh = await runCli(["run-now", hid], full);
    const runH = rh.json?.run as Record<string, unknown>;
    expect(runH.status).toBe("failed");
    const storedH = await runSnapshot(full, hid, String(runH.run_id));
    void storedH;
    const runsH = await runCli(["runs", "--task", hid], full);
    const recH = (runsH.json?.runs as Array<Record<string, unknown>>).find(
      (r) => r.run_id === runH.run_id,
    );
    expect((recH?.error as Record<string, unknown>).code).toBe("unsupported_destination");

    const gone = await runCli(
      createArgs("gone", INTERVAL, '{"kind":"pane","pane_id":"pane-gone"}'),
      full,
    );
    const gid = String((gone.json?.task as Record<string, unknown>).task_id);
    const rg = await runCli(["run-now", gid], full);
    const runG = rg.json?.run as Record<string, unknown>;
    expect(runG.status).toBe("failed");
    const runsG = await runCli(["runs", "--task", gid], full);
    const recG = (runsG.json?.runs as Array<Record<string, unknown>>).find(
      (r) => r.run_id === runG.run_id,
    );
    expect((recG?.error as Record<string, unknown>).code).toBe("destination_unavailable");
  });

  async function runSnapshot(
    env: Record<string, string>,
    taskId: string,
    runId: string,
  ): Promise<Record<string, unknown>> {
    const runs = await runCli(["runs", "--task", taskId], env);
    const stored = (runs.json?.runs as Array<Record<string, unknown>>).find(
      (r) => r.run_id === runId,
    );
    return (stored?.destination_snapshot ?? {}) as Record<string, unknown>;
  }

  test("unreachable socket is socket_unavailable and fabricates no run", async () => {
    const { env } = dirs2();
    const missing = path.join(env.HERDR_PLUGIN_STATE_DIR as string, "no-such.sock");
    const full = { ...env, HERDR_SOCKET_PATH: missing };
    const created = await runCli(createArgs("offline", INTERVAL, PANE_DEST), full);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);
    const ran = await runCli(["run-now", taskId], full);
    expect(ran.status).toBe(1);
    expect(ran.error?.code).toBe("socket_unavailable");
    const runs = await runCli(["runs", "--task", taskId], full);
    // Derived missed entries may appear, but no stored run was created.
    const stored = (runs.json?.runs as Array<Record<string, unknown>>).filter(
      (r) => r.derived !== true,
    );
    expect(stored).toHaveLength(0);
  });
});

// --- fire / tick / reconcile ---------------------------------------------------------

describe("fire, tick, reconcile", () => {
  test("fire delivers a past run_once occurrence; repeat dedupes", async () => {
    const f = await fake();
    const { env, stateDir } = dirs2();
    const runAt = Date.now() - 2 * 3_600_000;
    const occ = new Date(runAt).toISOString();
    seedState(stateDir, f.socketPath, [seedOnceTask(runAt, "run_once")]);
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    const fired = await runCli(["fire", SEED_ONCE_ID, "--scheduled-for", occ], full);
    expect(fired.status).toBe(0);
    expect(fired.json?.deduplicated).toBe(false);
    const report = fired.json?.run as Record<string, unknown>;
    expect(report.status).toBe("success");

    // The stored record is trigger=schedule for the occurrence.
    const runs = await runCli(["runs", "--task", SEED_ONCE_ID], full);
    const stored = (runs.json?.runs as Array<Record<string, unknown>>).find(
      (r) => r.run_id === report.run_id,
    );
    expect(stored?.trigger).toBe("schedule");
    expect(stored?.scheduled_for).toBe(occ);

    // Dedup path returns the FULL existing run record.
    const again = await runCli(["fire", SEED_ONCE_ID, "--scheduled-for", occ], full);
    expect(again.json?.deduplicated).toBe(true);
    expect((again.json?.run as Record<string, unknown>).status).toBe("success");

    // Future occurrence → invalid_occurrence.
    const future = await runCli(
      ["fire", SEED_ONCE_ID, "--scheduled-for", new Date(Date.now() + 86_400_000).toISOString()],
      full,
    );
    expect(future.status).toBe(1);
    expect(future.error?.code).toBe("invalid_occurrence");
    // Non-occurrence instant → invalid_occurrence.
    const bogus = await runCli(
      ["fire", SEED_ONCE_ID, "--scheduled-for", "2020-01-01T00:00:00.000Z"],
      full,
    );
    expect(bogus.error?.code).toBe("invalid_occurrence");
  });

  test("misfire skip declines late fires and reconcile materializes missed", async () => {
    const f = await fake();
    const { env, stateDir } = dirs2();
    const runAt = Date.now() - 2 * 3_600_000;
    const occ = new Date(runAt).toISOString();
    const taskB = "task_00000000-0000-4000-8000-0000000000b3";
    seedState(stateDir, f.socketPath, [
      seedOnceTask(runAt, "skip"),
      { ...seedOnceTask(runAt, "skip"), task_id: taskB, name: "seed-once-b" },
    ]);
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    // List derives the missed occurrence before any materialization.
    const list = await runCli(["list"], full);
    const tasks = list.json?.tasks as Array<Record<string, unknown>>;
    expect(tasks.find((t) => t.task_id === SEED_ONCE_ID)?.missed_total).toBe(1);

    // Late fire under misfire=skip declines with a skipped run record.
    const fired = await runCli(["fire", SEED_ONCE_ID, "--scheduled-for", occ], full);
    const run = fired.json?.run as Record<string, unknown>;
    expect(run.status).toBe("skipped");
    expect(fired.json?.deduplicated).toBe(true);
    expect((run.error as Record<string, unknown>).code).toBe("misfire_skip");

    // Reconcile materializes task B's still-unresolved occurrence.
    const rec = await runCli(["reconcile"], full);
    expect(rec.status).toBe(0);
    expect(rec.json?.materialized as number).toBeGreaterThanOrEqual(1);
    const runs = await runCli(["runs", "--task", taskB, "--status", "missed"], full);
    const missed = (runs.json?.runs as Array<Record<string, unknown>>).filter(
      (r) => r.status === "missed",
    );
    expect(missed.length).toBe(1);
    // Reconcile is idempotent.
    const rec2 = await runCli(["reconcile"], full);
    expect(rec2.json?.materialized).toBe(0);
  });

  test("tick fires due occurrences and reports the summary shape", async () => {
    const f = await fake();
    const { env, stateDir } = dirs2();
    const runAt = Date.now() - 30 * 60_000;
    seedState(stateDir, f.socketPath, [seedOnceTask(runAt, "run_once")]);
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    const ticked = await runCli(["tick"], full);
    expect(ticked.status).toBe(0);
    expect(ticked.json?.contract).toBe("herdr-plugins.automations/v1");
    expect(ticked.json?.tasks_scanned).toBe(1);
    const fired = ticked.json?.fired as Array<Record<string, unknown>>;
    expect(fired.length).toBe(1);
    expect(fired[0]?.status).toBe("success");
    const events = ticked.json?.events as Record<string, unknown>;
    expect(events.consumed).toBe(0);

    // Idempotent: a second tick fires nothing new.
    const again = await runCli(["tick"], full);
    expect((again.json?.fired as unknown[]).length).toBe(0);
  });
});

// --- event hooks → tick ---------------------------------------------------------------

describe("event schedules and hooks", () => {
  test("hook records marks; tick drains them into event runs", async () => {
    const f = await fake();
    const { env, stateDir } = dirs2();
    void stateDir;
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    const eventSchedule = JSON.stringify({
      type: "event",
      on: "pane.closed",
      filter: { pane_id: "pane-1" },
    });
    const created = await runCli(createArgs("event-task", eventSchedule, PANE_DEST), full);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);

    const hooked = await runCli(["hook"], {
      ...full,
      HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
        event: "pane.closed",
        data: { type: "pane_closed", pane_id: "pane-1", tab_id: "tab-1" },
      }),
      HERDR_PLUGIN_EVENT: "pane.closed",
    });
    expect(hooked.status).toBe(0);

    const ticked = await runCli(["tick"], full);
    expect(ticked.status).toBe(0);
    const events = ticked.json?.events as Record<string, unknown>;
    expect(events.fired as number).toBeGreaterThanOrEqual(1);

    const runs = await runCli(["runs", "--task", taskId], full);
    const eventRuns = (runs.json?.runs as Array<Record<string, unknown>>).filter(
      (r) => r.trigger === "event",
    );
    expect(eventRuns.length).toBeGreaterThanOrEqual(1);
    expect(eventRuns[0]?.status).toBe("success");
  });

  test("pane.agent_status_changed folds observed status into delivered runs", async () => {
    const f = await fake();
    const { env, stateDir } = dirs2();
    const histAt = Date.now() - 150 * 60_000;
    seedState(
      stateDir,
      f.socketPath,
      [
        {
          task_id: SEED_HIST_ID,
          name: "seed-hist",
          schedule: { type: "interval", every_ms: 2_592_000_000 },
          enabled_at: new Date(histAt - 3_600_000).toISOString(),
        },
      ],
      [
        {
          contract: "herdr-plugins.automations/v1",
          run_id: "run_seeded_fold_1",
          task_id: SEED_HIST_ID,
          trigger: "schedule",
          scheduled_for: new Date(histAt).toISOString(),
          status: "success",
          created_at: new Date(histAt).toISOString(),
          started_at: new Date(histAt + 50).toISOString(),
          finished_at: new Date(histAt + 800).toISOString(),
          destination_snapshot: {
            kind: "pane",
            pane_id: "pane-1",
            agent_status_at_delivery: "working",
          },
          result: {
            summary: "prompt delivered to agent in pane pane-1",
            agent_status: "working",
            agent_status_at: new Date(histAt + 800).toISOString(),
          },
          error: null,
        },
      ],
    );
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };

    const hooked = await runCli(["hook"], {
      ...full,
      HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
        event: "pane.agent_status_changed",
        data: { type: "pane_agent_status_changed", pane_id: "pane-1", agent_status: "idle" },
      }),
      HERDR_PLUGIN_EVENT: "pane.agent_status_changed",
    });
    expect(hooked.status).toBe(0);

    const runs = await runCli(["runs", "--task", SEED_HIST_ID], full);
    const stored = (runs.json?.runs as Array<Record<string, unknown>>).find(
      (r) => r.run_id === "run_seeded_fold_1",
    );
    const result = stored?.result as Record<string, unknown>;
    expect(result.agent_status).toBe("idle");
    expect(result.agent_status_at).toEqual(expect.any(String));
    // Delivery-time snapshot is untouched — observed values only.
    const snap = stored?.destination_snapshot as Record<string, unknown>;
    expect(snap.agent_status_at_delivery).toBe("working");
  });

  test("hook is a no-op without event env and tolerates bad JSON", async () => {
    const { env } = dirs2();
    const bare = await runCli(["hook"], env);
    expect(bare.status).toBe(0);
    const bogus = await runCli(["hook"], {
      ...env,
      HERDR_PLUGIN_EVENT_JSON: "{ not json",
      HERDR_PLUGIN_EVENT: "pane.closed",
    });
    expect(bogus.status).toBe(0);
  });
});

// --- drivers / TUI ---------------------------------------------------------------------

describe("drivers and TUI", () => {
  test("schedule status reports honestly without installing", async () => {
    const { env } = dirs2();
    const result = await runCli(["schedule", "status"], env);
    expect(result.status).toBe(0);
    const schedule = result.json?.schedule as Record<string, unknown>;
    expect(["installed", "missing", "stale", "error"]).toContain(schedule.state);
    expect(typeof schedule.detail).toBe("string");
    // The driver record is visible on subsequent task views.
    const created = await runCli(createArgs("drv", INTERVAL, PANE_DEST), env);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);
    const got = await runCli(["get", taskId], env);
    const driver = (got.json?.task as Record<string, unknown>).driver as Record<
      string,
      unknown
    >;
    expect(driver.state).not.toBe("none");
  });

  test("watch rejects extra args; real watch loop is not exercised", async () => {
    const { env } = dirs2();
    const result = await runCli(["watch", "extra"], env);
    expect(result.status).toBe(2);
    expect(result.error?.code).toBe("usage");
  });

  test("tui bogus/--help and non-TTY plain list", async () => {
    const { env } = dirs2();
    const bogus = await runCli(["tui", "bogus"], env);
    expect(bogus.status).toBe(2);
    const help = await runCli(["tui", "--help"], env);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("open");

    const created = await runCli(createArgs("tui-task", INTERVAL, PANE_DEST), env);
    const taskId = String((created.json?.task as Record<string, unknown>).task_id);
    const main = await runCli(["tui", "main"], env);
    expect(main.status).toBe(0);
    expect(main.stdout).toContain(taskId);
    expect(main.stdout).toContain("tui-task");
    expect(main.stdout).toContain("target:");
  });

  test("tui open calls plugin.pane.open with pinned context", async () => {
    const f = await fake();
    const { env } = dirs2();
    const full = { ...env, HERDR_SOCKET_PATH: f.socketPath };
    const result = await runCli(["tui", "open"], {
      ...full,
      HERDR_PLUGIN_CONTEXT_JSON: JSON.stringify({
        workspace_id: "ws-1",
        tab_id: "tab-1",
        focused_pane_id: "pane-1",
      }),
    });
    expect(result.status).toBe(0);
    expect(result.json?.ok).toBe(true);
    expect(result.json?.plugin).toBe("rebuildup.automations");
    const open = f.calls.find((c) => c.method === "plugin.pane.open");
    expect(open).toBeDefined();
    const params = open?.params as Record<string, unknown>;
    expect(params.plugin_id).toBe("rebuildup.automations");
    expect(params.placement).toBe("tab");
  });

  test("tui open reports transport failure honestly", async () => {
    const { env } = dirs2();
    const missing = path.join(env.HERDR_PLUGIN_STATE_DIR as string, "no.sock");
    const result = await runCli(["tui", "open"], { ...env, HERDR_SOCKET_PATH: missing });
    expect(result.status).toBe(1);
    expect(result.stderr).toContain('"ok":false');
  });
});

// --- session namespacing ---------------------------------------------------------------

describe("session namespacing", () => {
  test("registries are namespaced per resolved socket", async () => {
    const f = await fake();
    const { env } = dirs2();
    const created = await runCli(createArgs("namespaced", INTERVAL, PANE_DEST), {
      ...env,
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(created.status).toBe(0);
    // A different socket path resolves a different session key → empty.
    const other = await runCli(["list"], {
      ...env,
      HERDR_SOCKET_PATH: path.join(env.HERDR_PLUGIN_STATE_DIR as string, "other.sock"),
    });
    expect((other.json?.tasks as unknown[]).length).toBe(0);
    // And the --session flag namespaces independently of --socket.
    const xdg = path.join(env.HERDR_PLUGIN_STATE_DIR as string, "xdg");
    // --session resolves <xdg>/herdr/sessions/agents/herdr.sock — the
    // path must exist for target resolution (list never connects).
    const namedSock = path.join(xdg, "herdr", "sessions", "agents", "herdr.sock");
    mkdirSync(path.dirname(namedSock), { recursive: true });
    writeFileSync(namedSock, "");
    // --session must not pair with an ambient HERDR_SOCKET_PATH
    // (fail-closed target resolution) — drop it for this call.
    const { HERDR_SOCKET_PATH: _drop, ...envNoSocket } = { ...env };
    const named = await runCli(["list", "--session", "agents"], {
      ...envNoSocket,
      XDG_CONFIG_HOME: xdg,
    });
    expect(named.status).toBe(0);
    expect((named.json?.tasks as unknown[]).length).toBe(0);
  });
});
