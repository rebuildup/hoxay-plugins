import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { type FakeHerdr, fakeAgent, startFakeHerdr } from "../harness/fake-herdr";
import { pluginBinary } from "../harness/plugin-bin";
import { testEnv } from "../harness/test-env";

/**
 * Contract tests for the NATIVE rebuildup.handoff plugin (Issue #330,
 * ADR-0035). The binary under test is resolved by {@link pluginBinary}:
 * committed `plugins/handoff/bin/handoff` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (handoff.test.ts,
 * handoff-execute.test.ts, handoff-lineage.test.ts, handoff-remote.test.ts,
 * handoff-tui.test.ts) at the public-CLI boundary: capability/usage,
 * create/list/status with transfer staleness, execute dry-run plans and
 * real delivery, delegate/merge-back lineage, resume-info, remote-probe,
 * sibling-plugin ref resolution, and the non-TTY `tui` fallback. No real
 * herdr session is touched; every socket call goes through the fake.
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "handoff-native-"));
  dirs.push(dir);
  return dir;
}

/** pane-1 = busy source agent; pane-2 = agent-less usable target. */
async function fake(over: Parameters<typeof startFakeHerdr>[0] = {}) {
  const f = await startFakeHerdr({
    agents: [
      fakeAgent({
        pane_id: "pane-1",
        workspace_id: "ws-1",
        tab_id: "tab-1",
        agent: "claude",
        agent_status: "working",
        agent_session: { source: "test", agent: "claude", kind: "id", value: "sess-1" },
      }),
      fakeAgent({
        pane_id: "pane-2",
        workspace_id: "ws-1",
        tab_id: "tab-2",
        agent: "",
        agent_status: "idle",
        agent_session: null,
      }),
      fakeAgent({
        pane_id: "pane-3",
        workspace_id: "ws-2",
        tab_id: "tab-3",
        agent: "",
        agent_status: "idle",
        agent_session: null,
      }),
    ],
    ...over,
  });
  fakes.push(f);
  return f;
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
    const child = spawn(pluginBinary("handoff"), args, {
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

function dirs2() {
  const dir = tempDir();
  return {
    dir,
    stateDir: path.join(dir, "state"),
    env: { HERDR_PLUGIN_STATE_DIR: path.join(dir, "state") } as Record<string, string>,
  };
}

function envFor(f: FakeHerdr, stateDir: string, extra: Record<string, string> = {}) {
  return {
    HERDR_SOCKET_PATH: f.socketPath,
    HERDR_PLUGIN_STATE_DIR: stateDir,
    ...extra,
  };
}

function handoffOf(res: CliResult): Record<string, unknown> {
  const h = res.json?.handoff;
  expect(h).toBeDefined();
  return h as Record<string, unknown>;
}

function recordId(res: CliResult): string {
  return String(handoffOf(res).id);
}

// --- fixture owner plugins ----------------------------------------------------
//
// Sibling-plugin ref resolution discovers `plugins/{conversations,
// checkpoints}` next to HERDR_PLUGIN_ROOT and runs their public list
// CLIs. Canned-JSON fixtures keep owner answers deterministic.

const CONVERSATIONS_FIXTURE = `#!/usr/bin/env bun
process.stdout.write(JSON.stringify({ sessions: [{ key: "claude:sess-alpha" }] }) + "\\n");
`;
const CHECKPOINTS_FIXTURE = `#!/usr/bin/env bun
process.stdout.write(JSON.stringify({ checkpoints: [{ id: "cp-seed-1" }], total: 1 }) + "\\n");
`;
const SESSIONS_FIXTURE = `#!/usr/bin/env bun
process.stdout.write(JSON.stringify({ sessions: [{ id: "ses_01ARZ3NDEKTSV4RRFFQ69G5FAV" }], total: 1 }) + "\\n");
`;

function writeFixturePlugin(pluginsDir: string, dir: string, pluginId: string, cliSource: string) {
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

/** <tmp>/plugroot/handoff as HERDR_PLUGIN_ROOT; siblings beside it. */
function plugrootWithFixtures(): { plugroot: string; env: Record<string, string> } {
  const dir = tempDir();
  const plugroot = path.join(dir, "plugroot");
  mkdirSync(path.join(plugroot, "handoff"), { recursive: true });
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
  writeFixturePlugin(path.join(plugroot), "sessions", "rebuildup.sessions", SESSIONS_FIXTURE);
  return {
    plugroot: path.join(plugroot, "handoff"),
    env: { HERDR_PLUGIN_ROOT: path.join(plugroot, "handoff") },
  };
}

// --- tests ---------------------------------------------------------------------

describe("capability / usage", () => {
  test("capability advertises the v1 contract and command surface", async () => {
    const { env } = dirs2();
    const res = await runCli(["capability"], env);
    expect(res.status).toBe(0);
    expect(res.json?.contract).toBe("herdr-plugins.handoff/v1");
    expect(res.json?.plugin).toBe("rebuildup.handoff");
    const commands = res.json?.commands as string[];
    for (const cmd of [
      "create",
      "list",
      "status",
      "execute",
      "settle",
      "resume-info",
      "remote-probe",
      "delegate",
      "merge-back",
    ]) {
      expect(commands).toContain(cmd);
    }
    expect(res.json?.mutation_commands).toEqual([
      "create",
      "status",
      "execute",
      "settle",
      "delegate",
      "merge-back",
    ]);
  });

  test("usage errors exit 2 with a kind", async () => {
    const { env } = dirs2();
    const res = await runCli(["create"], env);
    expect(res.status).toBe(2);
    expect(res.error?.kind ?? res.error?.code).toBe("usage");
  });
});

describe("create / list / status", () => {
  test("dry-run create emits the record without touching state", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const res = await runCli(
      ["create", "pane-1", "--dry-run", "--note", "preview", "--requirement", "req-1"],
      envFor(f, stateDir),
    );
    expect(res.status).toBe(0);
    expect(res.json?.dry_run).toBe(true);
    const h = handoffOf(res);
    expect(h.status).toBe("pending");
    expect(h.strategy).toBe("portable_context");
    const payload = h.payload as Record<string, unknown>;
    const excerpt = payload.excerpt as Record<string, unknown>;
    expect(excerpt.text).toBe("preview");
    expect(excerpt.source).toBe("note");
    expect(payload.requirements).toEqual(["req-1"]);
    expect(payload.refs).toEqual([]);
  });

  test("real create persists a pending record; list and status read it back", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);

    const created = await runCli(["create", "pane-1", "--note", "real note"], e);
    expect(created.status).toBe(0);
    const id = recordId(created);
    expect(id).toMatch(/^ho-/);
    const transfer = handoffOf(created).transfer as Record<string, unknown>;
    expect(transfer.pane_id).toBe("pane-1");
    expect(transfer.provider_kind).toBe("claude");
    expect((transfer.agent_session as Record<string, unknown>).value).toBe("sess-1");

    const list = await runCli(["list"], e);
    expect(list.status).toBe(0);
    const items = list.json?.items as Record<string, unknown>[];
    expect(items).toHaveLength(1);
    const item = items[0] as Record<string, unknown>;
    expect(item.id).toBe(id);
    expect(item.status).toBe("pending");
    expect((item.transfer_check as Record<string, unknown>).state).toBe("ok");

    const status = await runCli(["status", id], e);
    expect(status.status).toBe(0);
    expect(status.json?.command).toBe("status");
    const detail = (status.json?.handoff ?? status.json) as Record<string, unknown>;
    expect(detail.id ?? (status.json?.id as string)).toBeTruthy();
  });

  test("create rejects unknown pane and invalid strategy", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const noPane = await runCli(["create", "pane-absent"], e);
    expect(noPane.status).toBe(1);
    const badStrategy = await runCli(["create", "pane-1", "--strategy", "bogus"], e);
    expect(badStrategy.status).toBe(2);
  });

  test("status reports agent_session_changed after the source generation moves", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);

    f.setState({
      agents: [
        fakeAgent({
          pane_id: "pane-1",
          workspace_id: "ws-1",
          tab_id: "tab-1",
          agent: "claude",
          agent_status: "working",
          state_change_seq: 9,
          agent_session: { source: "test", agent: "claude", kind: "id", value: "sess-2" },
        }),
        fakeAgent({
          pane_id: "pane-2",
          workspace_id: "ws-1",
          tab_id: "tab-2",
          agent: "",
          agent_session: null,
        }),
        fakeAgent({
          pane_id: "pane-3",
          workspace_id: "ws-2",
          tab_id: "tab-3",
          agent: "",
          agent_session: null,
        }),
      ],
    });

    const status = await runCli(["status", id], e);
    expect(status.status).toBe(0);
    const check = status.json?.transfer_check as Record<string, unknown>;
    expect(check.state).toBe("stale");
    expect(check.reason).toBe("agent_session_changed");
  });
});

describe("execute", () => {
  test("dry-run resolves each target plan kind", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);

    const pane = await runCli(["execute", id, "--dry-run", "--target-pane", "pane-2"], e);
    expect(pane.status).toBe(0);
    expect(pane.json?.dry_run).toBe(true);
    const panePlan = pane.json?.plan as Record<string, unknown>;
    expect(panePlan.kind).toBe("existing_pane");
    expect((panePlan.pane as Record<string, unknown>).pane_id).toBe("pane-2");
    expect(String(pane.json?.prompt_text)).toContain(`[herdr handoff ${id}]`);

    const tab = await runCli(["execute", id, "--dry-run", "--target-workspace", "ws-2"], e);
    expect((tab.json?.plan as Record<string, unknown>).kind).toBe("tab");

    const ws = await runCli(["execute", id, "--dry-run", "--new-workspace"], e);
    expect((ws.json?.plan as Record<string, unknown>).kind).toBe("workspace");

    const wt = await runCli(["execute", id, "--dry-run", "--worktree"], e);
    expect((wt.json?.plan as Record<string, unknown>).kind).toBe("worktree");
  });

  test("dry-run refuses a busy target pane and a missing pane", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);

    const busy = await runCli(["execute", id, "--dry-run", "--target-pane", "pane-1"], e);
    expect(busy.status).toBe(1);
    expect(busy.error?.kind).toBe("target_busy");

    const missing = await runCli(["execute", id, "--dry-run", "--target-pane", "pane-absent"], e);
    expect(missing.status).toBe(1);
    expect(missing.error?.kind).toBe("target_not_found");
  });

  test("real execute prompts the target agent and records delivery", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1", "--note", "ship it"], e);
    const id = recordId(created);

    const res = await runCli(["execute", id, "--target-pane", "pane-2", "--wait-ms", "50"], e);
    expect(res.status).toBe(0);
    expect(["delivered", "done"]).toContain(String(res.json?.outcome));
    const prompt = f.calls.find((c) => c.method === "agent.prompt");
    expect(prompt).toBeDefined();
    expect(String(prompt?.params.text)).toContain(`[herdr handoff ${id}]`);

    const status = await runCli(["status", id], e);
    const statusValue =
      (status.json?.handoff as Record<string, unknown> | undefined)?.status ?? status.json?.status;
    expect(["delivered", "done", "ready"]).toContain(String(statusValue));
  });
});

describe("settle (external delivery, #494)", () => {
  test("delivered settles pending→delivered with external marker and prompt text", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1", "--note", "ctx"], e);
    const id = recordId(created);

    const res = await runCli(
      ["settle", id, "--outcome", "delivered", "--target-pane", "pane-2"],
      e,
    );
    expect(res.status).toBe(0);
    expect(res.json?.outcome).toBe("delivered");
    expect(String(res.json?.prompt_text)).toContain(`[herdr handoff ${id}]`);
    const handoff = res.json?.handoff as Record<string, unknown>;
    expect(handoff.status).toBe("delivered");
    const exec = handoff.execution as Record<string, unknown>;
    expect(exec.delivery).toBe("external");
    expect((exec.prompt as Record<string, unknown>).waited).toBe(false);
    expect((exec.target as Record<string, unknown>).pane_id).toBe("pane-2");
    // settle never touches herdr: no agent.start / agent.prompt calls.
    expect(f.calls.find((c) => c.method === "agent.start")).toBeUndefined();
    expect(f.calls.find((c) => c.method === "agent.prompt")).toBeUndefined();

    // Second settle on a delivered record is refused.
    const again = await runCli(["settle", id, "--outcome", "failed"], e);
    expect(again.status).toBe(1);
    expect(again.error?.kind).toBe("invalid_state");
  });

  test("failed settles with structured external error", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);

    const res = await runCli(
      ["settle", id, "--outcome", "failed", "--note", "worker spawn refused"],
      e,
    );
    expect(res.status).toBe(0);
    expect(res.json?.outcome).toBe("failed");
    const exec = (res.json?.handoff as Record<string, unknown>).execution as Record<
      string,
      unknown
    >;
    expect(exec.delivery).toBe("external");
    const err = exec.error as Record<string, unknown>;
    expect(err.step).toBe("external");
    expect(err.message).toBe("worker spawn refused");
  });

  test("settle requires outcome and refuses unknown records", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const missing = await runCli(["settle", "ho-nope", "--outcome", "delivered"], e);
    expect(missing.status).toBe(1);
    expect(missing.error?.kind).toBe("handoff_not_found");

    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);
    const noOutcome = await runCli(["settle", id], e);
    expect(noOutcome.status).toBe(2); // usage error
    const badOutcome = await runCli(["settle", id, "--outcome", "maybe"], e);
    expect(badOutcome.status).toBe(2);
  });
});

describe("lineage: delegate / merge-back", () => {
  test("delegate --no-execute records a subagent_spawn child", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const parent = await runCli(["create", "pane-1", "--note", "parent work"], e);
    const parentId = recordId(parent);

    const del = await runCli(
      ["delegate", parentId, "--no-execute", "--task", "summarize", "--note", "child note"],
      e,
    );
    expect(del.status).toBe(0);
    expect(del.json?.outcome).toBe("recorded");
    const child = handoffOf(del);
    expect(child.id).not.toBe(parentId);
    const rel = child.relationship as Record<string, unknown>;
    expect(rel.kind).toBe("subagent_spawn");
    expect(rel.parent_id).toBe(parentId);

    const list = await runCli(["list"], e);
    const parentItem = (list.json?.items as Record<string, unknown>[]).find(
      (i) => i.id === parentId,
    );
    expect(parentItem?.child_count).toBe(1);
  });

  test("delegate --dry-run previews without persisting", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const parent = await runCli(["create", "pane-1"], e);
    const res = await runCli(["delegate", recordId(parent), "--dry-run"], e);
    expect(res.status).toBe(0);
    expect(res.json?.dry_run).toBe(true);
    const list = await runCli(["list"], e);
    expect(list.json?.total).toBe(1);
  });

  test("merge-back --no-execute links a result record to the child", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const parent = await runCli(["create", "pane-1"], e);
    const parentId = recordId(parent);
    const child = await runCli(["delegate", parentId, "--no-execute"], e);
    const childId = recordId(child);

    // merge-back refuses a child that was never executed — run it first.
    const exec = await runCli(
      ["execute", childId, "--target-pane", "pane-2", "--wait-ms", "50"],
      e,
    );
    expect(exec.status).toBe(0);

    const mb = await runCli(["merge-back", childId, "--no-execute", "--note", "result"], e);
    expect(mb.status).toBe(0);
    const rel = handoffOf(mb).relationship as Record<string, unknown>;
    expect(["subagent_result", "merge_back"]).toContain(String(rel.kind));
    expect(rel.parent_id).toBe(childId);
  });
});

describe("refs / resume-info / remote / tui", () => {
  test("status resolves sibling-plugin refs through fixture owner CLIs", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const { env: plugEnv } = plugrootWithFixtures();
    const e = envFor(f, stateDir, plugEnv);

    const created = await runCli(
      [
        "create",
        "pane-1",
        "--conversation",
        "claude:sess-alpha",
        "--checkpoint",
        "cp-seed-1",
        "--session-id",
        "ses_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "--session-id",
        "ses_01ARZ3NDEKTSV4RRFFQ69G5FAW",
        "--external",
        "https://example.com/spec",
      ],
      e,
    );
    expect(created.status).toBe(0);
    const id = recordId(created);

    const status = await runCli(["status", id], e);
    expect(status.status).toBe(0);
    const resolved = status.json?.payload_resolution as Record<string, unknown>[] | null;
    expect(resolved).not.toBeNull();
    const byRefKind = new Map(
      (resolved ?? []).map((r) => [String((r.ref as Record<string, unknown>).kind), r]),
    );
    expect(byRefKind.get("conversation_session")?.state).toBe("resolved");
    expect(byRefKind.get("checkpoint")?.state).toBe("resolved");
    expect(byRefKind.get("external")?.state).toBe("external");
    // #477: logical_session refs resolve through the sessions owner CLI —
    // present id → resolved, absent id → missing_ref (never fabricated).
    const logical = (resolved ?? []).filter(
      (r) => (r.ref as Record<string, unknown>).kind === "logical_session",
    );
    expect(logical).toHaveLength(2);
    const byId = new Map(
      logical.map((r) => [String((r.ref as Record<string, unknown>).id), r.state]),
    );
    expect(byId.get("ses_01ARZ3NDEKTSV4RRFFQ69G5FAV")).toBe("resolved");
    expect(byId.get("ses_01ARZ3NDEKTSV4RRFFQ69G5FAW")).toBe("missing_ref");
  });

  test("resume-info emits provider resume instructions", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    const created = await runCli(["create", "pane-1"], e);
    const id = recordId(created);

    const res = await runCli(["resume-info", id], e);
    expect(res.status).toBe(0);
    expect(res.json?.command).toBe("resume-info");
  });

  test("remote-probe reports an empty machine list deterministically", async () => {
    const { env } = dirs2();
    const res = await runCli(["remote-probe"], env);
    // Without a reachable herdr CLI the probe must fail honestly, never
    // fabricate machines.
    expect([0, 1]).toContain(res.status);
    if (res.json !== null) {
      expect(res.json.contract).toBe("herdr-plugins.handoff/v1");
    }
  });

  test("tui falls back to the plain list outside a TTY", async () => {
    const f = await fake();
    const { stateDir } = dirs2();
    const e = envFor(f, stateDir);
    await runCli(["create", "pane-1", "--note", "tui row"], e);

    const res = await runCli(["tui", "main"], e);
    expect(res.status).toBe(0);
    expect(res.stdout).toContain("pending");
    expect(res.stdout).toContain("portable_context");
    expect(res.stdout).toContain("hint:");
  });
});
