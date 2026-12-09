import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import {
  type FakeHerdr,
  type FakeHerdrState,
  fakeAgent,
  startFakeHerdr,
} from "../harness/fake-herdr";
import { pluginBinary } from "../harness/plugin-bin";
import { testEnv } from "../harness/test-env";

/**
 * Contract tests for the NATIVE rebuildup.controls plugin (Issue #324,
 * ADR-0035). The binary under test is resolved by {@link pluginBinary}:
 * committed `plugins/controls/bin/controls` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (controls.test.ts,
 * controls-command.test.ts, controls-launch.test.ts, controls-tui.test.ts)
 * at the public-CLI boundary: usage errors, capability shape, every
 * agent.* command against a fake herdr socket (wire params asserted via
 * recorded calls), generation guards, blocked-agent honesty, launch
 * options, RPC/transport error kinds, and the non-TTY `tui` fallback +
 * `open` action. No real herdr session is touched.
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "controls-native-"));
  dirs.push(dir);
  return dir;
}

async function fake(over: Partial<FakeHerdrState> = {}) {
  const f = await startFakeHerdr(over);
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
    /* empty stderr */
  }
  return { status, stdout, stderr, json, error };
}

function runCli(
  args: string[],
  extra: Record<string, string> = {},
  stdin: "ignore" | "pipe" = "ignore",
): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(pluginBinary("controls"), args, {
      env: testEnv(extra),
      stdio: [stdin, "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (c: Buffer) => {
      stdout += c.toString("utf8");
    });
    child.stderr?.on("data", (c: Buffer) => {
      stderr += c.toString("utf8");
    });
    child.on("error", reject);
    child.on("close", (code) => resolve(parseOut(stdout, stderr, code ?? -1)));
  });
}

function callsOf(f: FakeHerdr, method: string) {
  return f.calls.filter((c) => c.method === method);
}

// --- capability / usage -------------------------------------------------------

describe("rebuildup.controls capability", () => {
  test("capability works offline and declares the contract", async () => {
    const result = await runCli(["capability"]);
    expect(result.status).toBe(0);
    const json = result.json as Record<string, unknown>;
    expect(json.contract).toBe("herdr-plugins.controls/v1");
    expect(json.command).toBe("capability");
    expect(json.read_only).toBe(false);
    expect(json.commands).toContain("send");
    expect(json.commands).toContain("interrupt");
    const providers = json.providers as Array<{ id: string; status: string }>;
    expect(providers.length).toBeGreaterThan(0);
    const dialogs = json.dialogs as Record<string, { status: string } | undefined>;
    expect(dialogs.approval?.status).toBe("unsupported");
  });

  test("no args prints help on stdout and exits 0", async () => {
    const result = await runCli([]);
    expect(result.status).toBe(0);
    expect(result.stdout).toContain("rebuildup.controls");
    expect(result.stdout).toContain("send <target>");
  });

  test("unknown command is a usage error", async () => {
    const result = await runCli(["bogus"]);
    expect(result.status).toBe(2);
    expect(result.error?.code).toBe("usage");
    expect(String(result.error?.message)).toContain("unknown command");
  });

  test("arity and flag validation are usage errors before any socket call", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath };
    for (const args of [
      ["send"],
      ["send", "pane-1"],
      ["send", "pane-1", "hi", "--wait-until", "bogus"],
      ["wait", "pane-1", "extra"],
      ["interrupt", "pane-1", "extra"],
      ["read", "pane-1", "--source", "bogus"],
      ["rename", "pane-1"],
      ["rename", "pane-1", "--name", "x", "--clear"],
      ["start", "pane-9"],
      ["start", "pane-9", "--agent", "claude", "--name", "Bad Name!"],
      ["start", "pane-9", "--agent", "claude", "--resume", "x", "--resume-from", "pane-1"],
    ]) {
      const r = await runCli(args, env);
      expect(r.status).toBe(2);
      expect(r.error?.code).toBe("usage");
    }
    // No agent.* mutation may have been attempted.
    expect(callsOf(f, "agent.prompt")).toHaveLength(0);
    expect(callsOf(f, "agent.start")).toHaveLength(0);
  });
});

// --- send / command ------------------------------------------------------------

describe("send / command", () => {
  test("send resolves target, echoes identity, and forwards wait params", async () => {
    const f = await fake();
    const result = await runCli(
      ["send", "pane-1", "hello", "world", "--wait-until", "idle", "--timeout-ms", "5000"],
      { HERDR_SOCKET_PATH: f.socketPath },
    );
    expect(result.status).toBe(0);
    const json = result.json as Record<string, unknown>;
    expect(json.contract).toBe("herdr-plugins.controls/v1");
    expect(json.command).toBe("send");
    expect(json.waited).toBe(true);
    const identity = json.identity as Record<string, unknown>;
    expect(identity.pane_id).toBe("pane-1");
    expect(identity.agent).toBe("claude");
    expect(identity.agent_session).toEqual({
      agent: "claude",
      kind: "id",
      value: "sess-1",
    });
    expect(identity.state_change_seq).toBe(7);
    const prompts = callsOf(f, "agent.prompt");
    expect(prompts).toHaveLength(1);
    expect(prompts[0]?.params.text).toBe("hello world");
    expect(prompts[0]?.params.wait).toEqual({ until: ["idle"], timeout_ms: 5000 });
  });

  test("send to a blocked agent fails requires_interactive_input without prompting", async () => {
    const f = await fake({ agents: [fakeAgent({ agent_status: "blocked" })] });
    const result = await runCli(["send", "pane-1", "hi"], {
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("requires_interactive_input");
    expect(callsOf(f, "agent.prompt")).toHaveLength(0);
  });

  test("unknown target keeps the upstream RPC code as kind", async () => {
    const f = await fake();
    const result = await runCli(["send", "pane-99", "hi"], {
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("agent_not_found");
    expect(String(result.error?.message)).toContain("agent_not_found:");
  });

  test("--expect-* guards abort stale_generation before the mutation", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath };
    const ok = await runCli(
      [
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
      env,
    );
    expect(ok.status).toBe(0);
    const bad = await runCli(["send", "pane-1", "hi", "--expect-state-seq", "8"], env);
    expect(bad.status).toBe(1);
    expect(bad.error?.kind).toBe("stale_generation");
    expect(callsOf(f, "agent.prompt")).toHaveLength(1);
  });

  test("command builds /name args text and marks the result fragile", async () => {
    const f = await fake();
    const result = await runCli(["command", "pane-1", "/model", "opus", "--wait"], {
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(result.status).toBe(0);
    const json = result.json as Record<string, unknown>;
    expect(json.command_name).toBe("/model");
    expect(json.text).toBe("/model opus");
    expect(json.fragile).toBe(true);
    expect(json.passthrough).toBe("agent.prompt");
    const prompts = callsOf(f, "agent.prompt");
    expect(prompts[0]?.params.text).toBe("/model opus");
  });

  test("command without a leading slash is a usage error", async () => {
    const f = await fake();
    const result = await runCli(["command", "pane-1", "model"], {
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(result.status).toBe(2);
    expect(callsOf(f, "agent.prompt")).toHaveLength(0);
  });
});

// --- wait / interrupt / read / rename -------------------------------------------

describe("wait / interrupt / read / rename", () => {
  test("wait forwards until/timeout and echoes result", async () => {
    const f = await fake({ agents: [fakeAgent({ agent_status: "working" })] });
    const result = await runCli(
      ["wait", "pane-1", "--until", "idle", "--until", "done", "--timeout-ms", "3000"],
      { HERDR_SOCKET_PATH: f.socketPath },
    );
    expect(result.status).toBe(0);
    const waits = callsOf(f, "agent.wait");
    expect(waits).toHaveLength(1);
    expect(waits[0]?.params).toMatchObject({
      target: "pane-1",
      until: ["idle", "done"],
      timeout_ms: 3000,
    });
  });

  test("interrupt defaults to esc and honors --key/--keys", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath };
    await runCli(["interrupt", "pane-1"], env);
    await runCli(["interrupt", "pane-1", "--key", "ctrl-c", "--key", "esc"], env);
    await runCli(["interrupt", "pane-1", "--keys", "ctrl-c, esc ,"], env);
    const keys = callsOf(f, "agent.send_keys");
    expect(keys).toHaveLength(3);
    expect(keys[0]?.params.keys).toEqual(["esc"]);
    expect(keys[1]?.params.keys).toEqual(["ctrl-c", "esc"]);
    expect(keys[2]?.params.keys).toEqual(["ctrl-c", "esc"]);
    const first = await runCli(["interrupt", "pane-1"], env);
    expect((first.json as Record<string, unknown>).pty_level).toBe(true);
  });

  test("read forwards source/lines/format and strip_ansi defaults", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath };
    await runCli(["read", "pane-1"], env);
    await runCli(["read", "pane-1", "--format", "ansi"], env);
    // Contract fix vs pinned TS: --no-strip-ansi is a real boolean flag
    // (controls-v1.md), not a value flag — strip_ansi:false reaches wire.
    await runCli(["read", "pane-1", "--format", "text", "--no-strip-ansi"], env);
    const reads = callsOf(f, "agent.read");
    expect(reads).toHaveLength(3);
    expect(reads[0]?.params.strip_ansi).toBe(true);
    expect(reads[1]?.params.strip_ansi).toBe(false);
    expect(reads[2]?.params.strip_ansi).toBe(false);
  });

  test("rename --name / --clear map to agent.rename params", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath };
    await runCli(["rename", "pane-1", "--name", "worker-1"], env);
    await runCli(["rename", "pane-1", "--clear"], env);
    const renames = callsOf(f, "agent.rename");
    expect(renames).toHaveLength(2);
    expect(renames[0]?.params.name).toBe("worker-1");
    expect(renames[1]?.params.name).toBeNull();
  });
});

// --- start ---------------------------------------------------------------------

describe("start", () => {
  test("start forwards kind/name/args and echoes launch + identity", async () => {
    const f = await fake({
      startedAgent: fakeAgent({
        pane_id: "pane-9",
        agent: "codex",
        agent_session: { source: "test", agent: "codex", kind: "id", value: "sess-9" },
      }),
    });
    const result = await runCli(
      [
        "start",
        "pane-9",
        "--agent",
        "claude",
        "--name",
        "worker-1",
        "--model",
        "opus",
        "--permission-mode",
        "full-access",
      ],
      { HERDR_SOCKET_PATH: f.socketPath },
    );
    expect(result.status).toBe(0);
    const json = result.json as Record<string, unknown>;
    const launch = json.launch as Record<string, unknown>;
    expect(launch.kind).toBe("claude");
    expect(launch.requested_kind).toBe("claude");
    expect(launch.name).toBe("worker-1");
    expect(launch.pane_id).toBe("pane-9");
    const starts = callsOf(f, "agent.start");
    expect(starts).toHaveLength(1);
    expect(starts[0]?.params.name).toBe("worker-1");
    expect(starts[0]?.params.kind).toBe("claude");
    expect(starts[0]?.params.pane_id).toBe("pane-9");
    expect(Array.isArray(starts[0]?.params.args)).toBe(true);
    expect((starts[0]?.params.args as string[]).join(" ")).toContain("--model");
  });

  test("unsupported launch option fails before agent.start", async () => {
    const f = await fake();
    const result = await runCli(
      ["start", "pane-9", "--agent", "gemini", "--name", "e-1", "--permission-mode", "auto"],
      { HERDR_SOCKET_PATH: f.socketPath },
    );
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("unsupported_launch_option");
    expect(callsOf(f, "agent.start")).toHaveLength(0);
  });

  test("--resume-from with no agent_session fails no_agent_session", async () => {
    const f = await fake({ agents: [fakeAgent({ agent_session: null })] });
    const result = await runCli(
      ["start", "pane-9", "--agent", "aider", "--name", "r-1", "--resume-from", "pane-1"],
      { HERDR_SOCKET_PATH: f.socketPath },
    );
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("no_agent_session");
    expect(callsOf(f, "agent.start")).toHaveLength(0);
  });

  test("agent.start RPC failure keeps the upstream code as kind", async () => {
    const f = await fake({ startError: { code: "pane_not_found", message: "no such pane" } });
    const result = await runCli(["start", "pane-9", "--agent", "claude", "--name", "e-2"], {
      HERDR_SOCKET_PATH: f.socketPath,
    });
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("pane_not_found");
    expect(String(result.error?.message)).toContain("pane_not_found:");
  });
});

// --- error surfaces ---------------------------------------------------------------

describe("error surfaces", () => {
  test("transport failure is session_unreachable; capability stays offline", async () => {
    const dead = path.join(tempDir(), "dead.sock");
    const env = { HERDR_SOCKET_PATH: dead };
    const cap = await runCli(["capability"], env);
    expect(cap.status).toBe(0);
    const send = await runCli(["send", "pane-1", "hi"], env);
    expect(send.status).toBe(1);
    expect(send.error?.kind).toBe("session_unreachable");
  });

  test("agent.get RPC error keeps herdr's code as kind", async () => {
    const f = await fake({
      agentGetError: { code: "session_locked", message: "session is locked" },
    });
    const result = await runCli(["wait", "pane-1"], { HERDR_SOCKET_PATH: f.socketPath });
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("session_locked");
  });
});

// --- TUI surface --------------------------------------------------------------------

describe("tui", () => {
  test("non-TTY main renders the honest plain-text agent list", async () => {
    const f = await fake();
    const result = await runCli(["tui", "main"], { HERDR_SOCKET_PATH: f.socketPath }, "pipe");
    expect(result.status).toBe(0);
    expect(result.stdout).toContain("pane-1\tclaude\tidle\tseq=7");
    expect(result.stdout).toContain("CLI: controls <cmd>");
  });

  test("open action calls plugin.pane.open through the socket", async () => {
    const f = await fake();
    const result = await runCli(["tui", "open"], { HERDR_SOCKET_PATH: f.socketPath });
    expect(result.status).toBe(0);
    const json = JSON.parse(result.stdout) as Record<string, unknown>;
    expect(json.ok).toBe(true);
    expect(json.plugin).toBe("rebuildup.controls");
    const opens = callsOf(f, "plugin.pane.open");
    expect(opens).toHaveLength(1);
    expect(opens[0]?.params.plugin_id).toBe("rebuildup.controls");
    expect(opens[0]?.params.placement).toBe("tab");
    expect(opens[0]?.params.entrypoint).toBe("main");
  });

  test("tui open surfaces pane.open RPC errors honestly", async () => {
    const f = await fake({ paneOpenError: { code: "target_required", message: "no target" } });
    const result = await runCli(["tui", "open"], { HERDR_SOCKET_PATH: f.socketPath });
    expect(result.status).toBe(1);
    const json = JSON.parse(result.stderr) as Record<string, unknown>;
    expect(json.ok).toBe(false);
  });

  test("unknown tui subcommand is a usage error", async () => {
    const result = await runCli(["tui", "bogus"]);
    expect(result.status).toBe(2);
    expect(result.stderr).toContain("unknown tui command");
  });
});
