import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { type FakeHerdr, fakeAgent, startFakeHerdr } from "../harness/fake-herdr";
import { pluginBinary } from "../harness/plugin-bin";
import { testEnv } from "../harness/test-env";

/**
 * Contract tests for the NATIVE rebuildup.artifacts plugin (Issue #325,
 * ADR-0035). The binary under test is resolved by {@link pluginBinary}:
 * committed `plugins/artifacts/bin/artifacts` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (artifacts.test.ts,
 * artifacts-registry.test.ts, artifacts-t3.test.ts, artifacts-t4.test.ts,
 * artifacts-tui.test.ts) at the public-CLI boundary: capability/usage,
 * register/list/get/search/verify/export/delete/deliver/gc against a fake
 * herdr socket (wire params asserted via recorded calls), honest error
 * kinds, and the non-TTY `tui` fallback. No real herdr session is touched.
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "artifacts-native-"));
  dirs.push(dir);
  return dir;
}

async function fake(over: Parameters<typeof startFakeHerdr>[0] = {}) {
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

/**
 * Per-test plugin state/config dirs: the registry persists across CLI
 * invocations, so each test gets an isolated pair via `extra`.
 */
function pluginDirs() {
  const root = tempDir();
  return {
    HERDR_PLUGIN_STATE_DIR: path.join(root, "state"),
    HERDR_PLUGIN_CONFIG_DIR: path.join(root, "config"),
  };
}

function runCli(
  args: string[],
  extra: Record<string, string> = {},
  stdin?: string,
): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(pluginBinary("artifacts"), args, {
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
    // Usage-error paths exit before reading stdin; swallow EPIPE.
    child.stdin?.on("error", () => {});
    if (stdin !== undefined) child.stdin?.end(stdin);
    child.on("error", reject);
    child.on("close", (code) => resolve(parseOut(stdout, stderr, code ?? -1)));
  });
}

function artifactIdOf(result: CliResult): string {
  const artifact = result.json?.artifact as Record<string, unknown> | undefined;
  expect(typeof artifact?.artifact_id).toBe("string");
  return artifact?.artifact_id as string;
}

// --- capability / usage ---------------------------------------------------------

describe("rebuildup.artifacts capability", () => {
  test("capability works offline and declares the stable contract", async () => {
    const result = await runCli(["capability"]);
    expect(result.status).toBe(0);
    const json = result.json as Record<string, unknown>;
    expect(json.contract).toBe("herdr-plugins.artifacts/v1");
    expect(json.contract_status).toBe("stable");
    expect(json.command).toBe("capability");
    expect(json.read_only).toBe(false);
    const implemented = json.implemented_commands as string[];
    for (const cmd of [
      "register",
      "list",
      "get",
      "search",
      "verify",
      "delete",
      "deliver",
      "gc",
      "export",
    ]) {
      expect(implemented).toContain(cmd);
    }
  });

  test("no args and unknown commands are usage errors", async () => {
    for (const args of [[], ["bogus"]]) {
      const result = await runCli(args);
      expect(result.status).toBe(2);
      expect(result.error?.code).toBe("usage");
    }
  });

  test("help emits the usage document", async () => {
    const result = await runCli(["help"]);
    expect(result.status).toBe(0);
    expect(result.json?.plugin).toBe("rebuildup.artifacts");
    expect(String(result.json?.usage)).toContain("register");
  });
});

describe("rebuildup.artifacts usage errors", () => {
  test("register requires exactly one of --path/--stdin", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    for (const args of [
      ["register"],
      ["register", "--path", "/tmp/x", "--stdin"],
      ["register", "--kind", "bogus", "--stdin"],
      ["register", "--storage", "bogus", "--stdin"],
      ["register", "--created-by", "bogus", "--stdin"],
      ["register", "--stdin", "extra"],
      ["register", "--bogus", "x", "--stdin"],
    ]) {
      const result = await runCli(args, env, args.includes("--stdin") ? "x" : undefined);
      expect(result.status).toBe(2);
      expect(result.error?.code).toBe("usage");
    }
  });

  test("get/search/verify/delete/deliver/gc arity and flag validation", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const cases: Array<[string[], string | undefined]> = [
      [["get"], undefined],
      [["get", "a", "b"], undefined],
      [["search"], undefined],
      [["search", "q", "extra"], undefined],
      [["verify", "a", "b"], undefined],
      [["delete"], undefined],
      [["delete", "a", "b"], undefined],
      [["deliver", "art-x"], undefined],
      [["deliver", "art-x", "--pane", "p1", "--agent", "p2"], undefined],
      [["gc"], undefined],
      [["gc", "--older-than", "not-a-date"], undefined],
      [["gc", "--older-than", "2030-01-01T00:00:00Z", "positional"], undefined],
      [["list", "positional"], undefined],
      [["export", "--limit", "-1"], undefined],
    ];
    for (const [args, stdin] of cases) {
      const result = await runCli(args, env, stdin);
      expect(result.status).toBe(2);
      expect(result.error?.code).toBe("usage");
    }
  });
});

// --- registry lifecycle ----------------------------------------------------------

describe("rebuildup.artifacts registry lifecycle", () => {
  test("register --stdin stores state_copy payload; list/get/search/verify/export see it", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const content = "<html><body>hello artifact</body></html>";
    const reg = await runCli(
      [
        "register",
        "--stdin",
        "--kind",
        "html",
        "--title",
        "Greeting",
        "--created-by",
        "cli",
        "--ref",
        "task-1",
      ],
      env,
      content,
    );
    expect(reg.status).toBe(0);
    const artifact = reg.json?.artifact as Record<string, unknown>;
    expect(artifact.artifact_id).toMatch(/^art-/);
    expect(artifact.kind).toBe("html");
    expect(artifact.title).toBe("Greeting");
    expect((artifact.storage as Record<string, unknown>).mode).toBe("state_copy");
    expect(artifact.refs).toEqual(["task-1"]);

    const list = await runCli(["list"], env);
    expect(list.status).toBe(0);
    expect(list.json?.total).toBe(1);
    const items = list.json?.artifacts as Array<Record<string, unknown>>;
    expect(items[0]?.artifact_id).toBe(artifact.artifact_id);

    const got = await runCli(["get", artifact.artifact_id as string], env);
    expect(got.status).toBe(0);
    expect((got.json?.artifact as Record<string, unknown>).artifact_id).toBe(artifact.artifact_id);

    // Search covers metadata only (title/kind/mime/refs), never payload.
    const search = await runCli(["search", "Greeting"], env);
    expect(search.status).toBe(0);
    expect(search.json?.total).toBe(1);

    const verify = await runCli(["verify", artifact.artifact_id as string], env);
    expect(verify.status).toBe(0);
    const results = verify.json?.results as Array<Record<string, unknown>>;
    expect(results[0]?.status).toBe("ok");

    const exp = await runCli(["export", "--kind", "html"], env);
    expect(exp.status).toBe(0);
    expect(exp.json?.returned).toBe(1);
    expect(exp.json?.complete).toBe(true);
    expect((exp.json?.filters as Record<string, unknown>).kind).toBe("html");
  });

  test("register --path records path_ref and owner pane/agent_session", async () => {
    const f = await fake({
      agents: [
        fakeAgent({
          pane_id: "pane-9",
          agent_session: { source: "t", agent: "claude", kind: "id", value: "sess-9" },
        }),
      ],
    });
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const file = path.join(tempDir(), "note.txt");
    writeFileSync(file, "path ref payload");
    const reg = await runCli(
      ["register", "--path", file, "--storage", "path_ref", "--pane", "pane-9"],
      env,
    );
    expect(reg.status).toBe(0);
    const artifact = reg.json?.artifact as Record<string, unknown>;
    expect((artifact.storage as Record<string, unknown>).mode).toBe("path_ref");
    const owner = artifact.owner as Record<string, unknown>;
    expect(owner.pane_id).toBe("pane-9");
    expect(owner.agent_session).toBe("sess-9");
  });

  test("mime/extension mismatch records warnings instead of refusing", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const file = path.join(tempDir(), "doc.pdf");
    // Concrete sniffed type (PNG magic) disagreeing with .pdf extension.
    writeFileSync(file, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]));
    const reg = await runCli(["register", "--path", file], env);
    expect(reg.status).toBe(0);
    const artifact = reg.json?.artifact as Record<string, unknown>;
    expect(Array.isArray(artifact.warnings)).toBe(true);
    expect((artifact.warnings as string[]).length).toBeGreaterThan(0);
  });

  test("unreachable session fails with session_unreachable", async () => {
    const missing = path.join(tempDir(), "no-such.sock");
    const result = await runCli(["list"], {
      HERDR_SOCKET_PATH: missing,
      ...pluginDirs(),
    });
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("session_unreachable");
  });

  test("gc is offline plugin-state work and needs no session", async () => {
    const dirsEnv = pluginDirs();
    const f = await fake();
    const live = { HERDR_SOCKET_PATH: f.socketPath, ...dirsEnv };
    const reg = await runCli(["register", "--stdin", "--kind", "file"], live, "gc-target");
    expect(reg.status).toBe(0);
    const gc = await runCli(
      ["gc", "--older-than", "2999-01-01T00:00:00Z", "--dry-run"],
      // Dead socket: gc never dials session.snapshot.
      { HERDR_SOCKET_PATH: path.join(tempDir(), "dead.sock"), ...dirsEnv },
    );
    expect(gc.status).toBe(0);
    expect(gc.json?.command).toBe("gc");
    expect(gc.json?.dry_run).toBe(true);
    const entries = gc.json?.entries as Array<Record<string, unknown>>;
    expect(entries.some((e) => e.action === "would_delete")).toBe(true);
  });
});

// --- deliver / delete ------------------------------------------------------------

describe("rebuildup.artifacts deliver and delete", () => {
  async function registered(env: Record<string, string>) {
    const reg = await runCli(
      ["register", "--stdin", "--kind", "file", "--title", "payload"],
      env,
      "deliver me",
    );
    expect(reg.status).toBe(0);
    return artifactIdOf(reg);
  }

  test("deliver --agent sends agent.prompt with the artifact path", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const id = await registered(env);
    const res = await runCli(["deliver", id, "--agent", "pane-1", "--note", "please"], env);
    expect(res.status).toBe(0);
    expect(res.json?.method).toBe("agent.prompt");
    const calls = f.calls.filter((c) => c.method === "agent.prompt");
    expect(calls).toHaveLength(1);
    expect(calls[0]?.params.target).toBe("pane-1");
    expect(String(calls[0]?.params.text)).toContain(id);
  });

  test("deliver --pane sends pane.send_text literal text", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const id = await registered(env);
    const res = await runCli(["deliver", id, "--pane", "pane-1"], env);
    expect(res.status).toBe(0);
    expect(res.json?.method).toBe("pane.send_text");
    const calls = f.calls.filter((c) => c.method === "pane.send_text");
    expect(calls).toHaveLength(1);
    expect(calls[0]?.params.pane_id).toBe("pane-1");
  });

  test("deliver refuses stale panes and missing artifacts honestly", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const stale = await runCli(["deliver", "art-nope", "--pane", "ghost-pane"], env);
    expect(stale.status).toBe(1);
    const id = await registered(env);
    const ghost = await runCli(["deliver", id, "--pane", "ghost-pane"], env);
    expect(ghost.status).toBe(1);
    expect(ghost.error?.code).not.toBe("usage");
  });

  test("delete removes the record; second delete is not_found", async () => {
    const f = await fake();
    const env = { HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() };
    const id = await registered(env);
    const del = await runCli(["delete", id], env);
    expect(del.status).toBe(0);
    expect(del.json?.artifact_id).toBe(id);
    const again = await runCli(["delete", id], env);
    expect(again.status).toBe(1);
    expect(again.error?.code).toBe("artifact_not_found");
    const missing = await runCli(["delete", "art-ghost"], env);
    expect(missing.status).toBe(1);
  });
});

// --- tui fallback -----------------------------------------------------------------

describe("rebuildup.artifacts tui", () => {
  test("non-TTY stdin renders the plain-text list, never a fake TUI", async () => {
    const f = await fake();
    const child = spawn(pluginBinary("artifacts"), ["tui"], {
      env: testEnv({ HERDR_SOCKET_PATH: f.socketPath, ...pluginDirs() }),
      stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdin?.end("");
    let stdout = "";
    child.stdout?.on("data", (c: Buffer) => {
      stdout += c.toString("utf8");
    });
    const code = await new Promise<number | null>((resolve) =>
      child.on("close", (c) => resolve(c)),
    );
    expect(code).toBe(0);
    expect(stdout).toContain("artifacts: registry empty");
    expect(stdout).toContain("hint:");
  });

  test("tui unknown subcommand is a usage error", async () => {
    const result = await runCli(["tui", "bogus"]);
    expect(result.status).toBe(2);
    expect(result.stderr).toContain("unknown tui command");
  });
});
