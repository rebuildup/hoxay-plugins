import { afterAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { startFakeHerdr, type FakeHerdr } from "./helpers/fake-herdr";
import { inboxPluginRootFixture } from "./helpers/inbox-bin";
import { projectsBinary } from "./helpers/projects-bin";
import { testEnv } from "./helpers/test-env";

/**
 * Contract tests for the NATIVE rebuildup.projects plugin (Issue #333,
 * ADR-0035). The binary under test is resolved by {@link projectsBinary}:
 * committed `plugins/projects/bin/projects` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the public CLI boundary exercised by the retired TS
 * suite and the TS↔Rust parity harness (scripts/diff-projects.ts):
 * capability/usage, registry CRUD, repo membership, settings allow-list,
 * script resolution, run-record reads, hook marks, discover, and the
 * non-TTY TUI fallbacks. No real herdr session is touched; socket-backed
 * steps go through the fake.
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "projects-native-"));
  dirs.push(dir);
  return dir;
}

function git(cwd: string, args: string[]): void {
  const r = spawnSync("git", args, { cwd, encoding: "utf8", env: testEnv() });
  if (r.status !== 0) throw new Error(`git ${args.join(" ")}: ${r.stderr}`);
}

/** Shared fixture repo with a t3.json script layer. */
const repoA = (() => {
  const dir = realpathSync(tempDir());
  git(dir, ["init", "-b", "main"]);
  git(dir, ["config", "user.email", "t@t"]);
  git(dir, ["config", "user.name", "t"]);
  writeFileSync(path.join(dir, "a.txt"), "one\n");
  writeFileSync(
    path.join(dir, "t3.json"),
    `${JSON.stringify({ scripts: [{ name: "build", command: "echo ok" }] }, null, 2)}\n`,
  );
  git(dir, ["add", "."]);
  git(dir, ["commit", "-qm", "init"]);
  git(dir, ["remote", "add", "origin", "https://example.com/repo-a.git"]);
  return dir;
})();

const repoB = (() => {
  const dir = realpathSync(tempDir());
  git(dir, ["init", "-b", "main"]);
  git(dir, ["config", "user.email", "t@t"]);
  git(dir, ["config", "user.name", "t"]);
  writeFileSync(path.join(dir, "b.txt"), "two\n");
  git(dir, ["add", "."]);
  git(dir, ["commit", "-qm", "init"]);
  return dir;
})();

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
    const child = spawn(projectsBinary(), args, {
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

/** Per-test isolated plugin dirs + pinned inbox fixture (drain safety). */
function pluginEnv(): { stateDir: string; extra: Record<string, string> } {
  const dir = tempDir();
  const stateDir = path.join(dir, "state");
  const configDir = path.join(dir, "config");
  mkdirSync(configDir, { recursive: true });
  writeFileSync(
    path.join(configDir, "config.json"),
    `${JSON.stringify({ inboxRoot: inboxPluginRootFixture() }, null, 2)}\n`,
  );
  return {
    stateDir,
    extra: {
      HERDR_PLUGIN_STATE_DIR: stateDir,
      HERDR_PLUGIN_CONFIG_DIR: configDir,
      HERDR_PROJECTS_ROOT_GIT: path.join(import.meta.dir, "..", "plugins", "git"),
    },
  };
}

afterAll(async () => {
  for (const f of fakes) await f.close();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

describe("rebuildup.projects native contract", () => {
  test("capability advertises the v1 contract and command surface", async () => {
    const { extra } = pluginEnv();
    const r = await runCli(["capability"], extra);
    expect(r.status).toBe(0);
    expect(r.json?.contract).toBe("herdr-plugins.projects/v1");
    expect(r.json?.plugin).toBe("rebuildup.projects");
    expect(r.json?.commands as string[]).toContain("scripts");
  });

  test("unknown command fails with usage envelope", async () => {
    const { extra } = pluginEnv();
    const r = await runCli(["frobnicate"], extra);
    expect(r.status).toBe(2);
    expect(r.error?.code).toBe("usage");
    expect(String(r.error?.message)).toContain("unknown command: frobnicate");
  });

  test("registry lifecycle: register → list → show → update → pin/archive", async () => {
    const { extra } = pluginEnv();
    const reg = await runCli(["register", repoA, "--id", "p1", "--title", "One"], extra);
    expect(reg.status).toBe(0);
    expect(reg.json?.command).toBe("register");

    const list = await runCli(["list"], extra);
    expect(list.status).toBe(0);
    const projects = list.json?.projects as Record<string, unknown>[];
    expect(projects).toHaveLength(1);
    expect(projects[0]?.id).toBe("p1");
    expect(projects[0]?.title).toBe("One");

    const show = await runCli(["show", "p1"], extra);
    expect(show.status).toBe(0);
    expect((show.json?.project as Record<string, unknown>)?.id).toBe("p1");

    const upd = await runCli(["update", "p1", "--title", "Uno", "--pinned"], extra);
    expect(upd.status).toBe(0);

    const arc = await runCli(["archive", "p1"], extra);
    expect(arc.status).toBe(0);
    const listAll = await runCli(["list", "--all"], extra);
    const all = listAll.json?.projects as Record<string, unknown>[];
    expect(all[0]?.archived).toBe(true);
    expect(all[0]?.pinned).toBe(true);
    const listVisible = await runCli(["list"], extra);
    expect((listVisible.json?.projects as unknown[]).length).toBe(0);

    const missing = await runCli(["show", "ghost"], extra);
    expect(missing.status).toBe(1);
    expect(missing.error?.kind).toBe("project_not_found");
  });

  test("repos add/list/remove manage membership with honest errors", async () => {
    const { extra } = pluginEnv();
    await runCli(["register", repoA, "--id", "p1"], extra);
    const add = await runCli(["repos", "add", "p1", "--path", repoB], extra);
    expect(add.status).toBe(0);
    const list = await runCli(["repos", "list", "p1"], extra);
    expect(list.status).toBe(0);
    expect((list.json?.repos as unknown[]).length).toBe(2);

    // Re-adding an existing member is an idempotent no-op (parity-verified).
    const dup = await runCli(["repos", "add", "p1", "--path", repoA], extra);
    expect(dup.status).toBe(0);
    const ghost = await runCli(["repos", "add", "ghost", "--path", repoB], extra);
    expect(ghost.status).toBe(1);
    expect(ghost.error?.kind).toBe("project_not_found");

    const rm = await runCli(["repos", "remove", "p1", "--path", repoB], extra);
    expect(rm.status).toBe(0);
    const after = await runCli(["repos", "list", "p1"], extra);
    expect((after.json?.repos as unknown[]).length).toBe(1);
  });

  test("settings enforce the allow-list and persist per project", async () => {
    const { extra } = pluginEnv();
    await runCli(["register", repoA, "--id", "p1"], extra);
    const bad = await runCli(["settings", "set", "p1", "evilKey", "x"], extra);
    expect(bad.status).toBe(1);
    expect(bad.error?.kind).toBe("settings_key_not_allowed");

    const set = await runCli(
      ["settings", "set", "p1", "defaultProjectScripts", '[{"name":"d","command":"echo d"}]'],
      extra,
    );
    expect(set.status).toBe(0);
    const get = await runCli(["settings", "get", "p1"], extra);
    expect(get.status).toBe(0);
    const settings = get.json?.settings as Record<string, unknown>;
    expect(settings.defaultProjectScripts).toBeDefined();

    const unset = await runCli(["settings", "unset", "p1", "defaultProjectScripts"], extra);
    expect(unset.status).toBe(0);
  });

  test("scripts list resolves t3.json for registered and bare repos", async () => {
    const { extra } = pluginEnv();
    await runCli(["register", repoA, "--id", "p1"], extra);
    const byProject = await runCli(["scripts", "list", "p1"], extra);
    expect(byProject.status).toBe(0);
    const scripts = byProject.json?.scripts as Record<string, unknown>[];
    expect(scripts.map((s) => s.name)).toContain("build");

    const byPath = await runCli(["scripts", "list", repoA], extra);
    expect(byPath.status).toBe(0);
    expect((byPath.json?.scripts as unknown[]).length).toBeGreaterThan(0);

    const unregistered = await runCli(["scripts", "list", repoB], extra);
    expect(unregistered.status).toBe(0);
    expect(unregistered.json?.scripts).toEqual([]);
  });

  test("scripts results/logs read run records honestly (empty + missing)", async () => {
    const { extra } = pluginEnv();
    const results = await runCli(["scripts", "results"], extra);
    expect(results.status).toBe(0);
    expect(results.json?.runs).toEqual([]);

    const logs = await runCli(["scripts", "logs", "run-nope"], extra);
    expect(logs.status).toBe(1);
    expect(logs.error?.kind).toBe("run_not_found");
  });

  test("hook records a worktree.created mark drained by scripts results", async () => {
    const fake = await startFakeHerdr({ agents: [] });
    fakes.push(fake);
    const { extra } = pluginEnv();
    const hookEnv = {
      ...extra,
      HERDR_SOCKET_PATH: fake.socketPath,
      HERDR_PLUGIN_EVENT: "worktree.created",
      HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
        event: "worktree.created",
        data: { type: "worktree_created", worktree: { path: repoB } },
      }),
    };
    const hook = await runCli(["hook"], hookEnv);
    expect(hook.status).toBe(0);

    const results = await runCli(["scripts", "results"], {
      ...extra,
      HERDR_SOCKET_PATH: fake.socketPath,
    });
    expect(results.status).toBe(0);
    const triggers = results.json?.triggers as Record<string, unknown> | undefined;
    expect(triggers?.pending_remaining).toBe(0);
    expect(JSON.stringify(triggers?.skipped)).toContain("repo_not_registered");
  });

  test("discover returns an empty repo list against an empty snapshot", async () => {
    const fake = await startFakeHerdr({ agents: [] });
    fakes.push(fake);
    const { extra } = pluginEnv();
    const r = await runCli(["discover"], { ...extra, HERDR_SOCKET_PATH: fake.socketPath });
    expect(r.status).toBe(0);
    expect(r.json?.command).toBe("discover");
    expect(r.json?.repos).toEqual([]);
  });

  test("non-TTY tui fallbacks print honest plain-text guidance", async () => {
    const { extra } = pluginEnv();
    const reg = await runCli(["tui", "main"], extra);
    // Non-TTY stdin → plain-text project list + CLI hint, exit 0.
    expect(reg.status).toBe(0);
    expect(reg.stdout).toContain("hint:");

    // Bare repo path target: unregistered repos get an honest empty
    // scripts overview on the non-TTY fallback.
    const scr = await runCli(["tui-scripts", "main", repoB], extra);
    expect(scr.status).toBe(0);
    expect(scr.stdout.length).toBeGreaterThan(0);
    // Unknown project id fails honestly.
    const ghost = await runCli(["tui-scripts", "main", "ghost"], extra);
    expect(ghost.status).toBe(1);
  });
});
