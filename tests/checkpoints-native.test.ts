import { afterAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { checkpointsBinary } from "./helpers/checkpoints-bin";
import { herdrSocketEndpoint, testEnv } from "./helpers/test-env";

/**
 * Contract tests for the NATIVE rebuildup.checkpoints plugin (Issue
 * #328, ADR-0035). The binary under test is resolved by
 * {@link checkpointsBinary}: committed `plugins/checkpoints/bin/checkpoints`
 * prebuilt, then cargo `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (checkpoints.test.ts,
 * checkpoints-auto.test.ts, checkpoints-group.test.ts,
 * checkpoints-tui.test.ts) at the public-CLI boundary: capability/usage,
 * create/list/show/diff/plan/delete round-trips against real git repos,
 * restore safety (pre_restore capture, shared-worktree refusal,
 * --force), save/restore-group honesty, gc/prune retention, the
 * agent-status hook → lazy auto-capture drain, and the non-TTY `tui`
 * fallback + `tui open` against a fake herdr socket. No real herdr
 * session is touched; pane resolution always targets a dead or fake
 * socket via scrubbed env.
 */

const dirs: string[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "checkpoints-native-"));
  dirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

const BIN = checkpointsBinary();
const CONTRACT = "herdr-plugins.checkpoints/v1";

function git(cwd: string, args: string[]): string {
  const result = spawnSync("git", args, {
    cwd,
    encoding: "utf8",
    env: testEnv({
      GIT_AUTHOR_NAME: "test",
      GIT_AUTHOR_EMAIL: "test@example.com",
      GIT_COMMITTER_NAME: "test",
      GIT_COMMITTER_EMAIL: "test@example.com",
    }),
  });
  if (result.status !== 0) {
    throw new Error(`git ${args.join(" ")}: ${result.stderr}`);
  }
  return result.stdout;
}

function initRepo(): string {
  const dir = realpathSync(tempDir());
  git(dir, ["init", "-b", "main"]);
  git(dir, ["config", "core.autocrlf", "false"]);
  writeFileSync(path.join(dir, "a.txt"), "one\n");
  writeFileSync(path.join(dir, ".gitignore"), "ignored.log\n");
  git(dir, ["add", "."]);
  git(dir, ["commit", "-m", "init"]);
  return dir;
}

function dirtyWorktree(repo: string): void {
  writeFileSync(path.join(repo, "a.txt"), "two — modified\n");
  writeFileSync(path.join(repo, "staged.txt"), "staged\n");
  git(repo, ["add", "staged.txt"]);
  writeFileSync(path.join(repo, "untracked.txt"), "untracked\n");
  writeFileSync(path.join(repo, "ignored.log"), "never captured\n");
}

// A guaranteed-nonexistent socket: every CLI spawn gets
// HERDR_SOCKET_PATH pointed here unless a test overrides it, so pane
// resolution can never reach the developer's live herdr session.
const DEAD_SOCKET = path.join(tempDir(), "no-such-herdr.sock");

interface CliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  error: Record<string, unknown> | null;
}

function parseCliOutput(stdout: string, stderr: string, status: number): CliResult {
  let json: Record<string, unknown> | null = null;
  let error: Record<string, unknown> | null = null;
  try {
    json = JSON.parse(stdout) as Record<string, unknown>;
  } catch {
    /* usage output */
  }
  try {
    error = (JSON.parse(stderr) as { error?: Record<string, unknown> }).error ?? null;
  } catch {
    /* empty stderr */
  }
  return { status, stdout, stderr, json, error };
}

function cliEnv(extra?: Record<string, string>): Record<string, string> {
  return testEnv({
    HERDR_PLUGIN_STATE_DIR: process.env.HERDR_PLUGIN_STATE_DIR,
    HERDR_PLUGIN_CONFIG_DIR: process.env.HERDR_PLUGIN_CONFIG_DIR,
    HERDR_SOCKET_PATH: DEAD_SOCKET,
    ...extra,
  });
}

function runCli(args: string[], extraEnv?: Record<string, string>): CliResult {
  const result = spawnSync(BIN, args, {
    encoding: "utf8",
    env: cliEnv(extraEnv),
    timeout: 30_000,
  });
  return parseCliOutput(result.stdout, result.stderr, result.status ?? -1);
}

function runCliAsync(args: string[], extraEnv?: Record<string, string>): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(BIN, args, { env: cliEnv(extraEnv) });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", reject);
    child.on("close", (code) => {
      resolve(parseCliOutput(stdout, stderr, code ?? -1));
    });
  });
}

function runHook(env: Record<string, string>): CliResult {
  const result = spawnSync(BIN, ["hook"], {
    encoding: "utf8",
    env: cliEnv(env),
    timeout: 15_000,
  });
  return parseCliOutput(result.stdout, result.stderr, result.status ?? -1);
}

// Async variant: the hook performs a `session.snapshot` request, so the
// in-process fake socket must keep running — spawnSync would deadlock
// the test's event loop (same reason socket-touching CLI calls use
// runCliAsync).
function runHookAsync(env: Record<string, string>): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(BIN, ["hook"], { env: cliEnv(env) });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", reject);
    child.on("close", (code) => {
      resolve(parseCliOutput(stdout, stderr, code ?? -1));
    });
  });
}

interface FakeAgent {
  agent_status: string;
  state_change_seq: number;
  agent_session?: { source: string; agent: string; kind: string; value: string } | null;
}

interface FakeCall {
  method: string;
  params: Record<string, unknown>;
}

/**
 * Minimal fake herdr socket: `session.snapshot` serves the given pane
 * list plus an agents record (mutable per test); everything else is
 * recorded in `calls` and answered `{}`. Pane `cwd` drives repo
 * resolution for create/save/discovery.
 */
async function fakeHerdr(
  panes: Array<{ pane_id: string; cwd?: string; workspace_id?: string; tab_id?: string }>,
  agents: Record<string, FakeAgent> = {},
): Promise<{
  socketPath: string;
  calls: FakeCall[];
  setAgent: (paneId: string, agent: FakeAgent) => void;
  close: () => Promise<void>;
}> {
  const socketPath = path.join(tempDir(), "fake-herdr.sock");
  const calls: FakeCall[] = [];
  const agentMap = new Map(Object.entries(agents));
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
        if (message.method !== "session.snapshot") {
          calls.push({ method: message.method ?? "", params: message.params ?? {} });
        }
        const result =
          message.method === "session.snapshot"
            ? {
                snapshot: {
                  session: { name: "test-session" },
                  panes: panes.map((p) => ({
                    pane_id: p.pane_id,
                    workspace_id: p.workspace_id ?? "ws-1",
                    tab_id: p.tab_id ?? "tab-1",
                    cwd: p.cwd,
                  })),
                  agents: Object.fromEntries(agentMap),
                },
              }
            : {};
        conn.write(`${JSON.stringify({ id: message.id, result })}\n`);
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
    setAgent: (paneId, agent) => {
      agentMap.set(paneId, agent);
    },
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}

function useStateDir(): string {
  const dir = tempDir();
  process.env.HERDR_PLUGIN_STATE_DIR = dir;
  process.env.HERDR_PLUGIN_CONFIG_DIR = path.join(dir, "config");
  return dir;
}

function expectOk(r: CliResult): Record<string, unknown> {
  expect(r.status).toBe(0);
  expect(r.json).not.toBeNull();
  expect(r.json?.contract).toBe(CONTRACT);
  // Read commands (list/show/diff/plan/capability) omit `ok`; mutation
  // payloads carry it — assert `!== false` so both shapes pass.
  expect(r.json?.ok).not.toBe(false);
  return r.json as Record<string, unknown>;
}

function expectErr(r: CliResult, kind?: string): Record<string, unknown> {
  expect(r.status).toBe(1);
  expect(r.error).not.toBeNull();
  if (kind) expect(r.error?.kind).toBe(kind);
  return r.error as Record<string, unknown>;
}

function checkpointOf(payload: Record<string, unknown>): Record<string, unknown> {
  return payload.checkpoint as Record<string, unknown>;
}

const t = (name: string, fn: () => void | Promise<void>) => test(name, fn, 30_000);

describe("checkpoints native cli", () => {
  t("capability advertises the v1 contract", () => {
    useStateDir();
    const payload = expectOk(runCli(["capability"]));
    expect(payload.plugin).toBe("rebuildup.checkpoints");
    expect(payload.read_only).toBe(false);
    expect(payload.mutation_commands).toContain("create");
    expect(payload.mutation_commands).toContain("restore-group");
    expect(payload.commands).toContain("gc");
  });

  t("usage errors exit 2 with the usage envelope", () => {
    useStateDir();
    const bogus = runCli(["bogus"]);
    expect(bogus.status).toBe(2);
    expect(bogus.error?.code).toBe("usage");
    const noTarget = runCli(["create"]);
    expect(noTarget.status).toBe(2);
    expect(noTarget.error?.code).toBe("usage");
    const help = runCli(["help"]);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("Usage:");
    const noArgs = runCli([]);
    expect(noArgs.status).toBe(0);
    expect(noArgs.stdout).toContain("Usage:");
  });

  t("create requires a repo target", () => {
    useStateDir();
    const r = runCli(["create"]);
    expect(r.status).toBe(2);
    expect(r.error?.code).toBe("usage");
  });

  t("create captures worktree state without touching the user index", () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const indexBefore = readFileSync(path.join(repo, ".git", "index"));

    const created = expectOk(runCli(["create", "--repo", repo, "--label", "wip"]));
    const entry = checkpointOf(created);
    expect(typeof entry.id).toBe("string");
    expect(entry.repo_root).toBe(repo);
    expect(entry.branch).toBe("main");
    expect(entry.kind).toBe("manual");
    expect(entry.label).toBe("wip");
    expect(String(entry.ref)).toMatch(/^refs\/herdr-plugins\/checkpoints\/[0-9a-f]{16}\//);
    // Hidden ref exists and resolves to a commit.
    const refName = String(entry.ref);
    expect(git(repo, ["rev-parse", "--verify", refName]).trim()).toBe(String(entry.commit));
    // User index untouched.
    expect(readFileSync(path.join(repo, ".git", "index"))).toEqual(indexBefore);
    // files_summary covers the dirty state, not ignored.log.
    expect(String(entry.files_summary)).toContain("a.txt");
    expect(String(entry.files_summary)).not.toContain("ignored.log");

    // list/show round-trip.
    const list = expectOk(runCli(["list", "--repo", repo]));
    const entries = list.checkpoints as Array<Record<string, unknown>>;
    expect(entries).toHaveLength(1);
    expect(entries[0]?.id).toBe(entry.id);

    const shown = expectOk(runCli(["show", String(entry.id)]));
    expect(checkpointOf(shown).id).toBe(entry.id);
    expect((shown.ref as Record<string, unknown>)?.exists).toBe(true);
    expect(String((shown.summary as Record<string, unknown>)?.output)).toContain(
      "herdr checkpoint",
    );

    // delete removes the state entry; the hidden ref is left for prune.
    expectOk(runCli(["delete", String(entry.id)]));
    const after = runCli(["show", String(entry.id)]);
    expectErr(after, "unknown_checkpoint");
  });

  t("list without --repo aggregates all repos; filters apply", () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    expectOk(runCli(["create", "--repo", repo1]));
    expectOk(runCli(["create", "--repo", repo2]));
    const all = expectOk(runCli(["list"]));
    expect((all.checkpoints as unknown[]).length).toBe(2);
    const only1 = expectOk(runCli(["list", "--repo", repo1]));
    expect((only1.checkpoints as unknown[]).length).toBe(1);
    const limited = expectOk(runCli(["list", "--limit", "1"]));
    expect((limited.checkpoints as unknown[]).length).toBe(1);
  });

  t("rejects non-repo, bare repo, and missing-dir targets honestly", () => {
    useStateDir();
    const plain = tempDir();
    writeFileSync(path.join(plain, "x.txt"), "x\n");
    const nonRepo = runCli(["create", "--repo", plain]);
    expectErr(nonRepo, "not_a_repo");

    const bare = path.join(tempDir(), "bare.git");
    git(tempDir(), ["init", "--bare", "-b", "main", bare]);
    const bareResult = runCli(["create", "--repo", bare]);
    expectErr(bareResult, "bare_repo");

    const missing = runCli(["create", "--repo", path.join(tempDir(), "nope")]);
    expect(missing.status).toBe(1);
    expect(missing.error).not.toBeNull();
  });

  t("unborn HEAD repo reports empty_repo", () => {
    useStateDir();
    const dir = realpathSync(tempDir());
    git(dir, ["init", "-b", "main"]);
    const r = runCli(["create", "--repo", dir]);
    expectErr(r, "empty_repo");
  });

  t("diff between two checkpoints and against HEAD", () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const c1 = checkpointOf(expectOk(runCli(["create", "--repo", repo])));
    writeFileSync(path.join(repo, "a.txt"), "three — second edit\n");
    const c2 = checkpointOf(expectOk(runCli(["create", "--repo", repo])));

    const d1 = expectOk(runCli(["diff", String(c1.id), String(c2.id)]));
    const diffText = JSON.stringify(d1);
    expect(diffText).toContain("a.txt");

    const dHead = expectOk(runCli(["diff", String(c1.id), "HEAD"]));
    expect(JSON.stringify(dHead)).toContain("a.txt");

    const bad = runCli(["diff", String(c1.id), "no-such-id"]);
    expect(bad.status).toBe(1);
    expect(bad.error).not.toBeNull();
  });

  t("diff rejects cross-repo checkpoint pairs", () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    dirtyWorktree(repo1);
    dirtyWorktree(repo2);
    const c1 = checkpointOf(expectOk(runCli(["create", "--repo", repo1])));
    const c2 = checkpointOf(expectOk(runCli(["create", "--repo", repo2])));
    const r = runCli(["diff", String(c1.id), String(c2.id)]);
    expect(r.status).toBe(1);
    expect(r.error).not.toBeNull();
  });

  t("plan reports files-to-change without mutating the worktree", () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo])));
    // Move the worktree forward so plan has something to undo.
    writeFileSync(path.join(repo, "a.txt"), "post-checkpoint\n");
    writeFileSync(path.join(repo, "post.txt"), "new untracked\n");

    const before = git(repo, ["status", "--porcelain"]);
    const plan = expectOk(runCli(["plan", String(entry.id)]));
    // The plan payload reports counts, not filenames.
    const planInfo = plan.plan as Record<string, unknown>;
    expect(planInfo.already_matches).toBe(false);
    expect(Number(planInfo.files_to_change)).toBeGreaterThan(0);
    expect(Number(planInfo.untracked_to_delete)).toBe(1);
    // Read-only: worktree untouched.
    expect(git(repo, ["status", "--porcelain"])).toBe(before);
  });

  t("restore round-trips worktree+index and always captures pre-restore", async () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo])));
    const targetContent = readFileSync(path.join(repo, "a.txt"), "utf8");

    // Mutate beyond the checkpoint.
    writeFileSync(path.join(repo, "a.txt"), "diverged\n");
    rmSync(path.join(repo, "staged.txt"));
    writeFileSync(path.join(repo, "post-restore-target.txt"), "should be deleted\n");

    // Restore verifies worktree isolation via the session: one live
    // pane on the repo is allowed without --force.
    const fake = await fakeHerdr([{ pane_id: "p1", cwd: repo }]);
    let restored: CliResult;
    try {
      restored = await runCliAsync(["restore", String(entry.id)], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
    } finally {
      await fake.close();
    }
    const restoredPayload = expectOk(restored);
    expect(restoredPayload.ok).toBe(true);
    // Worktree matches the checkpoint content.
    expect(readFileSync(path.join(repo, "a.txt"), "utf8")).toBe(targetContent);
    expect(existsSync(path.join(repo, "post-restore-target.txt"))).toBe(false);
    // A pre_restore checkpoint was captured for recovery.
    const list = expectOk(runCli(["list", "--repo", repo]));
    const kinds = (list.checkpoints as Array<Record<string, unknown>>).map((e) => e.kind);
    expect(kinds).toContain("pre_restore");
  });

  t("restore refuses shared worktrees unless --force", async () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo])));

    const fake = await fakeHerdr([
      { pane_id: "p1", cwd: repo },
      { pane_id: "p2", cwd: repo },
    ]);
    try {
      const refused = await runCliAsync(["restore", String(entry.id)], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      expect(refused.status).toBe(1);
      expect(refused.error?.kind).toBe("shared_worktree");

      const forced = await runCliAsync(["restore", String(entry.id), "--force"], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      expectOk(forced);
    } finally {
      await fake.close();
    }
  });

  t("restore rejects unknown ids and foreign --repo", () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo1])));

    expectErr(runCli(["restore", "no-such-id"]), "unknown_checkpoint");
    const foreign = runCli(["restore", String(entry.id), "--repo", repo2]);
    expect(foreign.status).toBe(1);
    expect(foreign.error).not.toBeNull();
  });

  t("create via pane id resolves the pane cwd through the socket", async () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    const fake = await fakeHerdr([{ pane_id: "pane-1", cwd: repo }]);
    try {
      const created = await runCliAsync(["create", "pane-1"], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      const payload = expectOk(created);
      expect(payload.pane_id).toBe("pane-1");
      expect(checkpointOf(payload).repo_root).toBe(repo);
      // Display-only metadata token projected onto the pane.
      const meta = fake.calls.find((c) => c.method === "pane.report_metadata");
      expect(meta).toBeDefined();
      expect(meta?.params.pane_id).toBe("pane-1");
      expect((meta?.params.tokens as Record<string, unknown>)?.checkpoint_latest).toBe(
        checkpointOf(payload).id,
      );
    } finally {
      await fake.close();
    }
  });

  t("state persists on disk under HERDR_PLUGIN_STATE_DIR", () => {
    const stateDir = useStateDir();
    const repo = initRepo();
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo])));
    const stateFile = path.join(stateDir, "state.json");
    expect(existsSync(stateFile)).toBe(true);
    const state = JSON.parse(readFileSync(stateFile, "utf8")) as {
      checkpoints?: Record<string, { id?: string }>;
    };
    expect(Object.keys(state.checkpoints ?? {})).toContain(String(entry.id));
  });
});

describe("checkpoints save / restore-group / retention", () => {
  t("save captures one checkpoint per repo under a shared group id", async () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    dirtyWorktree(repo1);
    dirtyWorktree(repo2);
    const saved = expectOk(runCli(["save", "--repo", repo1, "--repo", repo2, "--label", "bundle"]));
    const results = saved.results as Array<Record<string, unknown>>;
    expect(results).toHaveLength(2);
    expect(results.every((r) => r.ok === true)).toBe(true);
    const groupIds = new Set(
      results.map((r) => (r.checkpoint as Record<string, unknown>)?.group_id),
    );
    expect(groupIds.size).toBe(1);
    const groupId = [...groupIds][0] as string;
    expect(groupId).toMatch(/^grp-/);

    const grouped = expectOk(runCli(["list", "--group", groupId]));
    expect((grouped.checkpoints as unknown[]).length).toBe(2);
  });

  t("save discovers the repo set live from session pane cwds", async () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    const plain = tempDir();
    const fake = await fakeHerdr([
      { pane_id: "p1", cwd: repo1 },
      { pane_id: "p2", cwd: repo2 },
      { pane_id: "p3", cwd: plain },
    ]);
    try {
      const saved = await runCliAsync(["save"], { HERDR_SOCKET_PATH: fake.socketPath });
      const payload = expectOk(saved);
      const results = payload.results as Array<Record<string, unknown>>;
      // Two repos captured; the non-repo pane cwd is skipped honestly.
      expect(results.filter((r) => r.ok === true)).toHaveLength(2);
      const skipped = (payload.skipped_panes ?? []) as Array<Record<string, unknown>>;
      expect(skipped.length).toBeGreaterThanOrEqual(1);
    } finally {
      await fake.close();
    }
  });

  t("save reports per-repo failures without hiding them", () => {
    useStateDir();
    const repo = initRepo();
    const plain = tempDir();
    const r = runCli(["save", "--repo", repo, "--repo", plain]);
    // Partial failure honesty: ok:false payload + exit 1 + stderr doc.
    expect(r.status).toBe(1);
    expect(r.json?.ok).toBe(false);
    expect(r.error?.kind).toBe("partial_save");
    const results = r.json?.results as Array<Record<string, unknown>>;
    expect(results).toHaveLength(2);
    expect(results.filter((x) => x.ok === true)).toHaveLength(1);
    const failed = results.find((x) => x.ok === false);
    expect(failed?.error).toBeDefined();
  });

  t("restore-group restores every member with per-repo status", async () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    dirtyWorktree(repo1);
    dirtyWorktree(repo2);
    const saved = expectOk(runCli(["save", "--repo", repo1, "--repo", repo2]));
    const results = saved.results as Array<Record<string, unknown>>;
    const groupId = (results[0]?.checkpoint as Record<string, unknown>)?.group_id as string;

    // Diverge both worktrees, then restore the group.
    writeFileSync(path.join(repo1, "a.txt"), "diverged1\n");
    writeFileSync(path.join(repo2, "a.txt"), "diverged2\n");

    const fake = await fakeHerdr([
      { pane_id: "p1", cwd: repo1 },
      { pane_id: "p2", cwd: repo2 },
    ]);
    try {
      const restored = await runCliAsync(["restore-group", groupId], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      const payload = expectOk(restored);
      const members = payload.results as Array<Record<string, unknown>>;
      expect(members).toHaveLength(2);
      expect(members.every((m) => m.ok === true)).toBe(true);
      // The checkpoint captured the dirty state — restore returns it.
      expect(readFileSync(path.join(repo1, "a.txt"), "utf8")).toBe("two — modified\n");
      expect(readFileSync(path.join(repo2, "a.txt"), "utf8")).toBe("two — modified\n");
    } finally {
      await fake.close();
    }
  });

  t("restore-group reports partial failure honestly (ok:false, exit 1)", async () => {
    useStateDir();
    const repo1 = initRepo();
    const repo2 = initRepo();
    dirtyWorktree(repo1);
    dirtyWorktree(repo2);
    const saved = expectOk(runCli(["save", "--repo", repo1, "--repo", repo2]));
    const results = saved.results as Array<Record<string, unknown>>;
    const groupId = (results[0]?.checkpoint as Record<string, unknown>)?.group_id as string;

    // repo2 shared by two panes → its member restore fails; repo1 ok.
    const fake = await fakeHerdr([
      { pane_id: "p1", cwd: repo1 },
      { pane_id: "p2", cwd: repo2 },
      { pane_id: "p3", cwd: repo2 },
    ]);
    try {
      const r = await runCliAsync(["restore-group", groupId], {
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      expect(r.status).toBe(1);
      expect(r.json?.ok).toBe(false);
      expect(r.error?.kind).toBe("partial_restore");
    } finally {
      await fake.close();
    }
  });

  t("restore-group rejects unknown groups and --repo", () => {
    useStateDir();
    const repo = initRepo();
    const r = runCli(["restore-group", "grp-nonexistent"]);
    expect(r.status).toBe(1);
    expect(r.error).not.toBeNull();
    const withRepo = runCli(["restore-group", "grp-nonexistent", "--repo", repo]);
    expect(withRepo.status).toBe(2);
    expect(withRepo.error?.code).toBe("usage");
  });

  t("gc evicts beyond max-count, keeps newest, dry-run mutates nothing", () => {
    useStateDir();
    const repo = initRepo();
    for (let i = 0; i < 3; i += 1) {
      expectOk(runCli(["create", "--repo", repo]));
    }
    const dry = expectOk(runCli(["gc", "--repo", repo, "--max-count", "1", "--dry-run"]));
    expect(dry.dry_run).toBe(true);
    const dryDeleted = (dry.totals as Record<string, unknown>)?.would_delete;
    expect(dryDeleted).toBeGreaterThan(0);
    // Dry-run mutated nothing.
    const still = expectOk(runCli(["list", "--repo", repo]));
    expect((still.checkpoints as unknown[]).length).toBe(3);

    const applied = expectOk(runCli(["gc", "--repo", repo, "--max-count", "1"]));
    expect(applied.dry_run).toBe(false);
    const after = expectOk(runCli(["list", "--repo", repo]));
    expect((after.checkpoints as unknown[]).length).toBe(1);
  });

  t("gc/prune exit 1 with unreachable_repos when no repo can be evaluated", () => {
    useStateDir();
    const plain = tempDir();
    const r = runCli(["gc", "--repo", plain]);
    expect(r.status).toBe(1);
    expect(r.error?.kind).toBe("unreachable_repos");
    const p = runCli(["prune", "--repo", plain]);
    expect(p.status).toBe(1);
    expect(p.error?.kind).toBe("unreachable_repos");
  });

  t("prune deletes only refs the state index does not reference", () => {
    useStateDir();
    const repo = initRepo();
    const entry = checkpointOf(expectOk(runCli(["create", "--repo", repo])));
    const refName = String(entry.ref);

    // Orphan ref: a hidden ref no state entry references.
    const orphanCommit = git(repo, ["commit-tree", "HEAD^{tree}", "-m", "orphan"]);
    git(repo, [
      "update-ref",
      `refs/herdr-plugins/checkpoints/deadbeefdeadbeef/${entry.id}-orphan`,
      orphanCommit.trim(),
    ]);

    const pruned = expectOk(runCli(["prune", "--repo", repo]));
    expect(pruned.ok).toBe(true);
    // Referenced ref survives; orphan is gone.
    expect(() => git(repo, ["rev-parse", "--verify", refName])).not.toThrow();
    expect(() =>
      git(repo, [
        "rev-parse",
        "--verify",
        `refs/herdr-plugins/checkpoints/deadbeefdeadbeef/${entry.id}-orphan`,
      ]),
    ).toThrow();
  });
});

describe("checkpoints auto-capture hook", () => {
  const AGENT_SESSION = { source: "test", agent: "claude", kind: "id", value: "sess-1" };

  function statusEvent(paneId: string, status: string) {
    return {
      HERDR_PLUGIN_EVENT: "pane.agent_status_changed",
      HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
        event: "pane_agent_status_changed",
        data: { pane_id: paneId, agent_status: status },
      }),
    };
  }

  t("working→idle hook pends lazily; next CLI drains an auto checkpoint", async () => {
    useStateDir();
    const repo = initRepo();
    dirtyWorktree(repo);
    let seq = 1;
    const fake = await fakeHerdr([{ pane_id: "pane-1", cwd: repo }], {
      "pane-1": {
        agent_status: "working",
        state_change_seq: seq,
        agent_session: AGENT_SESSION,
      },
    });
    try {
      // First observation: working → last_status only, no pending mark.
      expect(
        (
          await runHookAsync({
            ...statusEvent("pane-1", "working"),
            HERDR_SOCKET_PATH: fake.socketPath,
          })
        ).status,
      ).toBe(0);
      // Flip to idle → next hook sees the working→idle edge.
      seq += 1;
      fake.setAgent("pane-1", {
        agent_status: "idle",
        state_change_seq: seq,
        agent_session: AGENT_SESSION,
      });
      expect(
        (
          await runHookAsync({
            ...statusEvent("pane-1", "idle"),
            HERDR_SOCKET_PATH: fake.socketPath,
          })
        ).status,
      ).toBe(0);

      // --no-drain leaves the mark pending (read-only surface contract).
      const pending = expectOk(
        runCli(["list", "--repo", repo, "--no-drain"], { HERDR_SOCKET_PATH: fake.socketPath }),
      );
      expect((pending.checkpoints as unknown[]).length).toBe(0);
      expect(pending.auto_captures).toBeUndefined();

      // Next normal invocation drains: auto checkpoint captured. Async —
      // the drain performs a live session.snapshot against the fake.
      const drained = expectOk(
        await runCliAsync(["list", "--repo", repo], { HERDR_SOCKET_PATH: fake.socketPath }),
      );
      const auto = (drained.auto_captures as Record<string, unknown>)?.captured as string[];
      expect(auto).toHaveLength(1);
      const entries = drained.checkpoints as Array<Record<string, unknown>>;
      expect(entries.some((e) => e.kind === "auto" && e.id === auto[0])).toBe(true);
    } finally {
      await fake.close();
    }
  });

  t("pane.closed drops pending marks", async () => {
    useStateDir();
    const repo = initRepo();
    let seq = 1;
    const fake = await fakeHerdr([{ pane_id: "pane-1", cwd: repo }], {
      "pane-1": { agent_status: "working", state_change_seq: seq, agent_session: AGENT_SESSION },
    });
    try {
      await runHookAsync({
        ...statusEvent("pane-1", "working"),
        HERDR_SOCKET_PATH: fake.socketPath,
      });
      seq += 1;
      fake.setAgent("pane-1", {
        agent_status: "idle",
        state_change_seq: seq,
        agent_session: AGENT_SESSION,
      });
      await runHookAsync({ ...statusEvent("pane-1", "idle"), HERDR_SOCKET_PATH: fake.socketPath });
      // Close the pane before any drain.
      expect(
        (
          await runHookAsync({
            HERDR_PLUGIN_EVENT: "pane.closed",
            HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
              event: "pane_closed",
              data: { pane_id: "pane-1" },
            }),
            HERDR_SOCKET_PATH: fake.socketPath,
          })
        ).status,
      ).toBe(0);
      const drained = expectOk(
        await runCliAsync(["list", "--repo", repo], { HERDR_SOCKET_PATH: fake.socketPath }),
      );
      expect((drained.checkpoints as unknown[]).length).toBe(0);
    } finally {
      await fake.close();
    }
  });

  t("unreachable session keeps marks pending; hook exits 0", () => {
    useStateDir();
    // No fake socket — HERDR_SOCKET_PATH points at DEAD_SOCKET.
    const hook = runHook({
      ...statusEvent("pane-9", "idle"),
      HERDR_SOCKET_PATH: DEAD_SOCKET,
    });
    expect(hook.status).toBe(0);
    // Bad JSON / missing env are silent no-ops.
    expect(
      runHook({ HERDR_PLUGIN_EVENT_JSON: "{ not json", HERDR_SOCKET_PATH: DEAD_SOCKET }).status,
    ).toBe(0);
    expect(runHook({ HERDR_SOCKET_PATH: DEAD_SOCKET }).status).toBe(0);
  });
});

describe("checkpoints tui", () => {
  t("non-TTY stdin renders the honest plain-text list", () => {
    useStateDir();
    const repo = initRepo();
    expectOk(runCli(["create", "--repo", repo]));
    const r = runCli(["tui"]);
    expect(r.status).toBe(0);
    expect(r.stdout).toContain("hint:");
    expect(r.stdout).toContain("[manual]");
    expect(r.stdout).not.toContain("\u001b[");
  });

  t("tui help and unknown commands", () => {
    useStateDir();
    const help = runCli(["tui", "--help"]);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("usage:");
    const bogus = runCli(["tui", "bogus"]);
    expect(bogus.status).toBe(2);
    expect(bogus.stderr).toContain("unknown tui command");
  });

  t("tui open calls plugin.pane.open with pinned env", async () => {
    useStateDir();
    const fake = await fakeHerdr([{ pane_id: "pane-1", cwd: tempDir() }]);
    try {
      const r = await runCliAsync(["tui", "open"], {
        HERDR_SOCKET_PATH: fake.socketPath,
        HERDR_PLUGIN_CONTEXT_JSON: JSON.stringify({
          workspace_id: "ws-1",
          tab_id: "tab-1",
          focused_pane_id: "pane-1",
        }),
      });
      // `tui open` emits {ok, plugin, pane} — no contract envelope.
      expect(r.status).toBe(0);
      expect(r.json?.ok).toBe(true);
      expect(r.json?.plugin).toBe("rebuildup.checkpoints");
      const open = fake.calls.find((c) => c.method === "plugin.pane.open");
      expect(open).toBeDefined();
      expect(open?.params.plugin_id).toBe("rebuildup.checkpoints");
      expect(open?.params.placement).toBe("tab");
      expect(open?.params.entrypoint).toBe("main");
      const env = open?.params.env as Record<string, string>;
      expect(env.HERDR_TUI_PANE_ID).toBe("pane-1");
      expect(env.HERDR_TUI_WORKSPACE_ID).toBe("ws-1");
    } finally {
      await fake.close();
    }
  });

  t("tui open fails closed without an explicit target", () => {
    useStateDir();
    const r = runCli(["tui", "open"], { HERDR_SOCKET_PATH: "" });
    // Empty socket env + no session → mutation target resolution fails.
    expect(r.status).toBe(1);
    expect(r.error?.kind === "target_required" || r.json?.ok === false).toBe(true);
  });
});
