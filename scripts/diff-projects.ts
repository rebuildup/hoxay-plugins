/**
 * TS↔Rust output-parity diff harness for rebuildup.projects
 * (Issue #333).
 *
 * Modeled on scripts/diff-handoff.ts (#330) / diff-textgen.ts (#331).
 * The TypeScript implementation is reconstructed on the fly:
 * `git archive` extracts `plugins/projects` + `packages` at the pinned
 * pre-removal commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/projects/src/cli.ts` / `src/tui.ts` /
 * `src/tui-scripts.ts` and the shipped `plugins/projects/bin/projects`
 * against IDENTICAL fixtures:
 *
 *   - per-side `HERDR_PLUGIN_STATE_DIR` / `HERDR_PLUGIN_CONFIG_DIR`
 *     (config.json pins `inboxRoot` at the shared inbox fixture and
 *     `HERDR_PROJECTS_ROOT_GIT` pins the real sibling git plugin for
 *     BOTH runtimes — identical sibling answers per side),
 *   - per-side fake herdr sockets serving session.snapshot (panes with
 *     cwd for `discover`/worktree association) plus the full runner
 *     pane lifecycle: workspace.create / pane.send_input /
 *     pane.send_keys / pane.wait_for_output / pane.process_info /
 *     pane.get / pane.read / pane.close / pane.report_metadata /
 *     plugin.pane.open. `pane.send_input` simulates script execution
 *     deterministically: command text containing a `__HERDR_DONE_*__`
 *     marker token gets canned output + a `=0` marker line appended;
 *     `pane.send_keys` (ctrl+c on stop) appends `=130`.
 *   - shared fixture git repositories (real `git init` + commit +
 *     remote): repoA carries a `t3.json` with scripts (incl.
 *     runOnWorktreeCreate), repoB has none.
 *   - per-side seeded `runs.json` + `runs/<id>.log` covering finished,
 *     failed, and still-running records for `scripts results|logs|stop`.
 *
 * Every step's stdout AND stderr (exit code included) plus the fake
 * socket calls recorded during the step are compared after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile values: ISO timestamps (per-path versioned —
 *     ms collisions must not desync a global counter), tmp paths,
 *     run/pane/workspace ids (random per side → sequential placeholders).
 *
 * Dynamic ids: CLI-created run ids are random per side, so steps
 * reference `{r1}`/`{r2}`… placeholders resolved per side from ids
 * harvested (in first-appearance order) out of every prior step's
 * stdout+stderr+socket calls. Seeded `run-seed-*` ids are fixed
 * literals and need no placeholder.
 *
 * Usage:
 *   bun scripts/diff-projects.ts [--ts-commit <sha>] [--keep] [--only <substr>]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/projects/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/projects-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { inboxPluginRootFixture } from "../tests/helpers/inbox-bin";
import { projectsBinary } from "../tests/helpers/projects-bin";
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
const onlyRe = onlyFilter ? new RegExp(onlyFilter) : null;

// --- resolve TS commit ----------------------------------------------------

function git(...gitArgs: string[]): string {
  const out = spawnSync("git", gitArgs, { cwd: REPO_ROOT, encoding: "utf8" });
  if (out.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")} failed: ${out.stderr}`);
  }
  return (out.stdout ?? "").trim();
}

const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/projects/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "projects-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/projects", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/projects/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/projects/src/tui.ts");
const tsTuiScripts = path.join(tsRoot, "plugins/projects/src/tui-scripts.ts");
const rsBin = projectsBinary();

// --- fixture git repositories (shared across sides) ------------------------

function sh(cmd: string, cwd: string, args: string[]): string {
  const out = spawnSync(cmd, args, { cwd, encoding: "utf8", env: testEnv() });
  if (out.status !== 0) throw new Error(`${cmd} ${args.join(" ")}: ${out.stderr}`);
  return out.stdout ?? "";
}

function initRepo(name: string, withT3: boolean): string {
  const dir = realpathSync(mkdtempSync(path.join(work, name)));
  sh("git", dir, ["init", "-b", "main"]);
  sh("git", dir, ["config", "user.email", "t@t"]);
  sh("git", dir, ["config", "user.name", "t"]);
  writeFileSync(path.join(dir, "a.txt"), "one\n");
  if (withT3) {
    writeFileSync(
      path.join(dir, "t3.json"),
      `${JSON.stringify(
        {
          $schema: "https://t3.codes/schema/t3.json",
          scripts: [
            {
              name: "build",
              command: "echo build-ok",
              icon: "hammer",
              runOnWorktreeCreate: true,
            },
            { name: "test", command: "echo test-ok", async: true },
            { name: "lint", command: "echo lint-ok", runOnSettle: true },
          ],
        },
        null,
        2,
      )}\n`,
    );
  }
  sh("git", dir, ["add", "."]);
  sh("git", dir, ["commit", "-qm", "init"]);
  sh("git", dir, ["remote", "add", "origin", `https://example.com/${name}.git`]);
  return dir;
}

const repoA = initRepo("repo-a", true);
const repoB = initRepo("repo-b", false);
const repoC = initRepo("repo-c", true); // unregistered: bare-path TUI target

// --- per-side environment ---------------------------------------------------

type Side = "ts" | "rs";

interface SideEnv {
  stateDir: string;
  configDir: string;
  socketPath: string;
  callsFile: string;
}

const sides: Record<Side, SideEnv> = { ts: null as never, rs: null as never };

function setupSide(side: Side): SideEnv {
  const dir = mkdtempSync(path.join(work, `${side}-`));
  const stateDir = path.join(dir, "state");
  const configDir = path.join(dir, "config");
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(configDir, { recursive: true });
  writeFileSync(
    path.join(configDir, "config.json"),
    `${JSON.stringify(
      {
        inboxRoot: inboxPluginRootFixture(),
        // Pin the sibling git plugin for BOTH runtimes: the Rust binary
        // resolves plugins/git via CARGO_MANIFEST_DIR anyway, but the TS
        // snapshot has no sibling dir — the env override keeps answers
        // identical without herdr-plugin-list discovery.
      },
      null,
      2,
    )}\n`,
  );
  // Seed runs.json + logs for results/logs/stop coverage.
  const runsDir = path.join(stateDir, "runs");
  mkdirSync(runsDir, { recursive: true });
  const now = "2025-01-01T00:00:00.000Z";
  const runBase = {
    project_id: "proj-seed",
    script: { id: "build", name: "build", command: "echo build-ok", source: "t3.json" },
    repo: { root: repoA, remote: "https://example.com/repo-a.git" },
    pane_id: "pane-seed-1",
    workspace_id: "ws-seed-1",
    tab_id: "tab-seed-1",
    cwd: repoA,
    command_line: "echo build-ok",
    started_at: now,
    host: "test-host",
    session_key: "test-session",
  };
  const runs = {
    version: 1,
    runs: {
      "run-seed-ok": {
        ...runBase,
        run_id: "run-seed-ok",
        finished_at: "2025-01-01T00:00:05.000Z",
        exit_code: 0,
        result: "success",
        log_path: path.join(runsDir, "run-seed-ok.log"),
      },
      "run-seed-fail": {
        ...runBase,
        run_id: "run-seed-fail",
        script: { id: "test", name: "test", command: "echo test-ok", source: "t3.json" },
        finished_at: "2025-01-01T00:01:05.000Z",
        exit_code: 3,
        result: "failed",
        error: "exit code 3",
        log_path: path.join(runsDir, "run-seed-fail.log"),
      },
      "run-seed-live": {
        ...runBase,
        run_id: "run-seed-live",
        result: "running",
        script: { id: "lint", name: "lint", command: "echo lint-ok", source: "t3.json" },
        pane_id: "pane-seed-live",
        workspace_id: "ws-seed-live",
        tab_id: "tab-seed-live",
      },
    },
  };
  writeFileSync(path.join(stateDir, "runs.json"), `${JSON.stringify(runs, null, 2)}\n`);
  writeFileSync(path.join(runsDir, "run-seed-ok.log"), "build-ok\n__HERDR_DONE_run-seed-ok__=0\n");
  writeFileSync(
    path.join(runsDir, "run-seed-fail.log"),
    "test-ok\n__HERDR_DONE_run-seed-fail__=3\n",
  );
  return { stateDir, configDir, socketPath: "", callsFile: path.join(dir, "calls.jsonl") };
}

// --- fake herdr socket ------------------------------------------------------

interface FakePane {
  pane_id: string;
  workspace_id: string;
  tab_id: string;
  alive: boolean;
  cwd: string | null;
  output: string;
  inputs: string[];
  keys: string[];
  /** Simulated foreground process cmdline for pane.process_info. */
  proc_cmdline: string | null;
}

interface FakeState {
  panes: FakePane[];
  nextPane: number;
}

async function startFakeProjectsHerdr(env: SideEnv): Promise<{
  socketPath: string;
  calls: { method: string; params: Record<string, unknown> }[];
  state: FakeState;
  close(): Promise<void>;
}> {
  const dir = mkdtempSync(path.join(work, `fake-${path.basename(path.dirname(env.stateDir))}-`));
  const socketPath = path.join(dir, "fake.sock");
  env.socketPath = socketPath;
  const calls: { method: string; params: Record<string, unknown> }[] = [];
  const state: FakeState = {
    panes: [
      // Pre-existing panes: one with a repo cwd (discover/worktrees),
      // one backing the seeded still-running record.
      {
        pane_id: "pane-seed-1",
        workspace_id: "ws-seed-1",
        tab_id: "tab-seed-1",
        alive: true,
        cwd: repoA,
        output: "",
        inputs: [],
        keys: [],
        proc_cmdline: null,
      },
      {
        pane_id: "pane-seed-live",
        workspace_id: "ws-seed-live",
        tab_id: "tab-seed-live",
        alive: true,
        cwd: repoB,
        output: "lint-ok partial\n",
        inputs: [],
        keys: [],
        proc_cmdline: "echo lint-ok",
      },
    ],
    nextPane: 1,
  };
  const findPane = (id: unknown): FakePane | undefined =>
    state.panes.find((p) => p.pane_id === id && p.alive);

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "session.snapshot": {
        return {
          result: {
            snapshot: {
              session: { name: "test-session" },
              panes: state.panes
                .filter((p) => p.alive)
                .map((p) => ({
                  pane_id: p.pane_id,
                  workspace_id: p.workspace_id,
                  tab_id: p.tab_id,
                  ...(p.cwd ? { cwd: p.cwd } : {}),
                })),
              agents: {},
            },
          },
        };
      }
      case "workspace.create": {
        const n = state.nextPane++;
        const pane: FakePane = {
          pane_id: `pane-new-${n}`,
          workspace_id: `ws-new-${n}`,
          tab_id: `tab-new-${n}`,
          alive: true,
          cwd: typeof params.cwd === "string" ? params.cwd : null,
          output: "",
          inputs: [],
          keys: [],
          proc_cmdline: null,
        };
        state.panes.push(pane);
        return {
          result: {
            workspace: { workspace_id: pane.workspace_id },
            tab: { tab_id: pane.tab_id, workspace_id: pane.workspace_id },
            root_pane: {
              pane_id: pane.pane_id,
              workspace_id: pane.workspace_id,
              tab_id: pane.tab_id,
            },
          },
        };
      }
      case "pane.send_input": {
        const pane = findPane(params.pane_id);
        if (!pane) return { error: { code: "pane_not_found", message: "gone" } };
        const text = typeof params.text === "string" ? params.text : "";
        pane.inputs.push(text);
        pane.output += `${text}\n`;
        // Simulate script execution: command submissions carry a
        // `__HERDR_DONE_<run>__` echo marker; emit canned output + =0.
        const m = /__HERDR_DONE_([A-Za-z0-9_-]+)__/.exec(text);
        if (m) {
          pane.output += "fake-script-output line1\nfake-script-output line2\n";
          pane.output += `__HERDR_DONE_${m[1]}__=0\n`;
          pane.proc_cmdline = null;
        } else {
          pane.proc_cmdline = text || pane.proc_cmdline;
        }
        return { result: { type: "input_sent", pane_id: pane.pane_id } };
      }
      case "pane.send_keys": {
        const pane = findPane(params.pane_id);
        if (!pane) return { error: { code: "pane_not_found", message: "gone" } };
        const keys = Array.isArray(params.keys) ? params.keys.map(String) : [];
        pane.keys.push(keys.join(","));
        // ctrl+c on a running script: shell reports marker exit 130.
        if (keys.some((k) => /ctrl\+c/i.test(k))) {
          pane.output += "fake-script-output interrupted\n";
          const last = [...pane.inputs].reverse().find((t) => /__HERDR_DONE_/.test(t));
          const m = last ? /__HERDR_DONE_([A-Za-z0-9_-]+)__/.exec(last) : null;
          if (m) pane.output += `__HERDR_DONE_${m[1]}__=130\n`;
          pane.proc_cmdline = null;
        }
        return { result: { type: "keys_sent", pane_id: pane.pane_id } };
      }
      case "pane.wait_for_output": {
        const pane = findPane(params.pane_id);
        if (!pane) return { error: { code: "pane_not_found", message: "gone" } };
        const match = (params.match ?? {}) as { type?: string; value?: string };
        const value = String(match.value ?? "");
        let matched = false;
        try {
          matched = new RegExp(value).test(pane.output);
        } catch {
          matched = pane.output.includes(value);
        }
        if (!matched) {
          return {
            error: {
              code: "wait_timeout",
              message: `timed out waiting for output match: ${value.slice(0, 60)}`,
            },
          };
        }
        return {
          result: {
            matched: true,
            pane_id: pane.pane_id,
            source: params.source ?? "recent",
          },
        };
      }
      case "pane.process_info": {
        const pane = findPane(params.pane_id);
        if (!pane) return { error: { code: "pane_not_found", message: "gone" } };
        return {
          result: {
            process_info: {
              shell_pid: 1000 + state.panes.indexOf(pane),
              foreground_processes: pane.proc_cmdline
                ? [
                    {
                      pid: 2000 + state.panes.indexOf(pane),
                      name: "sh",
                      argv0: "sh",
                      cmdline: pane.proc_cmdline,
                    },
                  ]
                : [],
            },
          },
        };
      }
      case "pane.get": {
        const pane = state.panes.find((p) => p.pane_id === params.pane_id);
        if (!pane || !pane.alive) {
          return { error: { code: "pane_not_found", message: "gone" } };
        }
        return {
          result: {
            pane: {
              pane_id: pane.pane_id,
              workspace_id: pane.workspace_id,
              tab_id: pane.tab_id,
            },
          },
        };
      }
      case "pane.read": {
        const pane = findPane(params.pane_id);
        if (!pane) return { error: { code: "pane_not_found", message: "gone" } };
        const lines = typeof params.lines === "number" ? params.lines : undefined;
        let text = pane.output;
        if (lines !== undefined) {
          const all = text.split("\n");
          text = all.slice(-lines).join("\n");
        }
        return { result: { read: { pane_id: pane.pane_id, text } } };
      }
      case "pane.close": {
        const pane = state.panes.find((p) => p.pane_id === params.pane_id);
        if (pane) pane.alive = false;
        return { result: { type: "pane_closed", pane_id: params.pane_id } };
      }
      case "pane.report_metadata":
        return { result: { type: "metadata_reported" } };
      case "plugin.pane.open": {
        return {
          result: {
            type: "pane_opened",
            pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
          },
        };
      }
      case "pane.send_text":
        return { result: { type: "text_sent", pane_id: params.pane_id, accepted: true } };
      default:
        return { error: { code: "method_not_found", message: `unknown method: ${method}` } };
    }
  };

  const server = net.createServer((conn) => {
    conn.on("error", () => {});
    if (process.env.DIFF_DEBUG) console.error(`[fake ${socketPath}] connection`);
    let buffer = "";
    conn.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      let newline = buffer.indexOf("\n");
      while (newline !== -1) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        newline = buffer.indexOf("\n");
        if (!line.trim()) continue;
        if (process.env.DIFF_DEBUG) console.error(`[fake] req: ${line.slice(0, 120)}`);
        const message = JSON.parse(line) as {
          id?: string;
          method?: string;
          params?: Record<string, unknown>;
        };
        const params = message.params ?? {};
        calls.push({ method: message.method ?? "", params });
        writeFileSync(env.callsFile, `${calls.map((c) => JSON.stringify(c)).join("\n")}\n`);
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

// --- fake `herdr` CLI for plugin discovery (TS snapshot has no siblings) ---

const fakeHerdrCli = path.join(work, "fake-herdr-cli.sh");
writeFileSync(
  fakeHerdrCli,
  `#!/bin/sh
# Answers 'herdr plugin list --json' with the real worktree plugin roots so
# the TS snapshot resolves the same sibling plugins the Rust binary does.
if [ "$1" = "plugin" ] && [ "$2" = "list" ]; then
  cat <<'EOF'
[{"plugin_id":"rebuildup.git","plugin_root":"${REPO_ROOT}/plugins/git"},{"plugin_id":"rebuildup.inbox","plugin_root":"${REPO_ROOT}/plugins/inbox"},{"plugin_id":"rebuildup.projects","plugin_root":"${REPO_ROOT}/plugins/projects"}]
EOF
  exit 0
fi
exit 1
`,
);
chmodSync(fakeHerdrCli, 0o755);

// --- side env + runner -------------------------------------------------------

const fakes: Record<Side, Awaited<ReturnType<typeof startFakeProjectsHerdr>> | null> = {
  ts: null,
  rs: null,
};

function sideEnv(side: Side): Record<string, string> {
  const s = sides[side];
  const env = testEnv() as Record<string, string>;
  env.HERDR_PLUGIN_STATE_DIR = s.stateDir;
  env.HERDR_PLUGIN_CONFIG_DIR = s.configDir;
  env.HERDR_SOCKET_PATH = s.socketPath;
  env.HERDR_BIN_PATH = fakeHerdrCli;
  env.HERDR_PROJECTS_ROOT_GIT = path.join(REPO_ROOT, "plugins", "git");
  env.HERDR_PLUGIN_ID = "rebuildup.projects";
  // Scrub ambient pane/session identity — the fake socket is the only
  // herdr this harness may touch.
  delete env.HERDR_PANE_ID;
  delete env.HERDR_SESSION;
  delete env.HERDR_PLUGIN_ROOT;
  return env;
}

interface StepResult {
  stdout: string;
  stderr: string;
  status: number | null;
  calls: { method: string; params: Record<string, unknown> }[];
}

interface RunResult {
  status: number;
  stdout: string;
  stderr: string;
}

// Async spawn is REQUIRED: the fake herdr sockets live in this process,
// and spawnSync would block the event loop so they could never respond.
async function runProc(
  cmd: string[],
  env: Record<string, string>,
  opts: { stdin?: string | undefined } = {},
): Promise<RunResult> {
  const proc = Bun.spawn(cmd, {
    env,
    cwd: work,
    stdout: "pipe",
    stderr: "pipe",
    stdin: opts.stdin === undefined ? "ignore" : "pipe",
  });
  const stdin = proc.stdin as { write(d: string): void; end(): void } | undefined;
  if (opts.stdin !== undefined && stdin) {
    stdin.write(opts.stdin);
    stdin.end();
  }
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

async function runSide(
  side: Side,
  argv: string[],
  opts: { stdin?: string | undefined; env?: Record<string, string> | undefined } = {},
): Promise<StepResult> {
  const s = sides[side];
  const before = fakes[side]?.calls.length;
  if (process.env.DIFF_DEBUG) {
    const e = sideEnv(side);
    console.error(`[run ${side}] sock=${e.HERDR_SOCKET_PATH} state=${e.HERDR_PLUGIN_STATE_DIR}`);
  }
  const [bin, ...rest] =
    side === "ts" ? (["bun", tsCli, ...argv] as const) : ([rsBin, ...argv] as const);
  const out = await runProc([bin, ...rest], { ...sideEnv(side), ...(opts.env ?? {}) }, opts);
  const calls = fakes[side]?.calls.slice(before ?? 0) ?? [];
  writeFileSync(s.callsFile, `${calls.map((c) => JSON.stringify(c)).join("\n")}\n`);
  return { stdout: out.stdout, stderr: out.stderr, status: out.status, calls };
}

async function runTsTui(file: string, argv: string[]): Promise<StepResult> {
  return runTsFile(file, argv);
}

async function runTsFile(
  file: string,
  argv: string[],
  envExtra?: Record<string, string>,
): Promise<StepResult> {
  const before = fakes.ts?.calls.length;
  const s = sides.ts;
  const out = await runProc(["bun", file, ...argv], { ...sideEnv("ts"), ...(envExtra ?? {}) });
  const calls = fakes.ts?.calls.slice(before ?? 0) ?? [];
  writeFileSync(s.callsFile, `${calls.map((c) => JSON.stringify(c)).join("\n")}\n`);
  return { stdout: out.stdout, stderr: out.stderr, status: out.status, calls };
}

// --- normalization ------------------------------------------------------------

// Per-path timestamp versioning: each JSON path tracks its own
// value→version map so wall-clock ms collisions cannot desync a global
// counter (same fix as diff-handoff.ts / diff-mcp.ts). State is fresh
// per document AND per side — versions must never leak across the
// ts/rs comparison or across steps.
const workReal = realpathSync(work);

function normalizeValue(
  value: unknown,
  p: string,
  tsVersions: Map<string, Map<string, number>>,
  idVersions: Map<string, number>,
  side: Side,
): unknown {
  if (typeof value === "string") {
    let v = value;
    // Per-side plugin dirs first (they embed side-specific tmp names).
    v = v.split(sides[side].socketPath).join("<sock>");
    v = v.split(sides[side].stateDir).join("<state>");
    v = v.split(sides[side].configDir).join("<config>");
    // tmp/work paths (realpath'd repos live under /private<work>).
    v = v.split(workReal).join("<work>");
    v = v.split(work).join("<work>");
    v = v.split(REPO_ROOT).join("<repo>");
    v = v.split(tmpdir()).join("<tmp>");
    // ISO-8601 timestamps → per-path versioned placeholder.
    if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/.test(v)) {
      let m = tsVersions.get(p);
      if (!m) {
        m = new Map();
        tsVersions.set(p, m);
      }
      if (!m.has(v)) m.set(v, m.size + 1);
      return `<ts${m.get(v)}>`;
    }
    // Random run/pane/workspace ids → sequential placeholders preserving
    // cross-references. Seeded `run-seed-*` literals stay literal.
    if (/^(run|pane|ws|tab)-[0-9a-z]{6,}$/.test(v) && !v.startsWith("run-seed")) {
      if (!idVersions.has(v)) idVersions.set(v, idVersions.size + 1);
      return `<id${idVersions.get(v)}>`;
    }
    // UUIDs / hex ids.
    if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(v)) {
      if (!idVersions.has(v)) idVersions.set(v, idVersions.size + 1);
      return `<id${idVersions.get(v)}>`;
    }
    // `session_unreachable` message wording is runtime-specific; the
    // structured kind/code fields are the contract.
    v = v.replace(
      /herdr session unreachable:[^\n"\\]*/g,
      "herdr session unreachable: connect <err>",
    );
    return v;
  }
  if (Array.isArray(value)) {
    return value.map((item, i) => normalizeValue(item, `${p}[${i}]`, tsVersions, idVersions, side));
  }
  if (value !== null && typeof value === "object") {
    const sortedKeys = Object.keys(value as Record<string, unknown>).sort();
    const obj: Record<string, unknown> = {};
    for (const k of sortedKeys) {
      // Additive capability fields (`build` provenance ADR-0037,
      // `command_metadata` #263) postdate the pinned TS snapshot;
      // covered by dedicated contract tests.
      if (k === "build" || k === "command_metadata") continue;
      obj[k] = normalizeValue(
        (value as Record<string, unknown>)[k],
        `${p}.${k}`,
        tsVersions,
        idVersions,
        side,
      );
    }
    return obj;
  }
  return value;
}

function normalizeDoc(doc: unknown, side: Side): unknown {
  return normalizeValue(doc, "$", new Map(), new Map(), side);
}

function normalizeText(text: string, side: Side): string {
  let v = text;
  v = v.split(sides[side].socketPath).join("<sock>");
  v = v.split(sides[side].stateDir).join("<state>");
  v = v.split(sides[side].configDir).join("<config>");
  v = v.split(workReal).join("<work>");
  v = v.split(work).join("<work>");
  v = v.split(REPO_ROOT).join("<repo>");
  v = v.split(tmpdir()).join("<tmp>");
  v = v.replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z/g, "<ts>");
  v = v.replace(/\b(run|pane|ws|tab)-[0-9a-z]{6,}\b/g, (m) =>
    m.startsWith("run-seed") ? m : `<id:${m.split("-")[0]}>`,
  );
  // The non-TTY hint names each runtime's real CLI entrypoint —
  // `bun run src/cli.ts` (TS) vs `projects` (shipped binary). Intentional,
  // self-referential difference; normalize rather than force false parity.
  v = v.replace(/CLI: (?:bun run src\/cli\.ts|projects) <cmd>/g, "CLI: <cli> <cmd>");
  // `session_unreachable` message wording is runtime-specific; the
  // structured kind/code fields are the contract.
  v = v.replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>");
  return v;
}

// --- comparison ----------------------------------------------------------------

const diffs: string[] = [];
const results: { label: string; ok: boolean }[] = [];

function compare(label: string, ts: StepResult, rs: StepResult, tsDoc?: unknown, rsDoc?: unknown) {
  const problems: string[] = [];
  if (ts.status !== rs.status) {
    problems.push(`exit ${ts.status} vs ${rs.status}`);
  }
  const tsOut =
    tsDoc !== undefined
      ? JSON.stringify(normalizeDoc(tsDoc, "ts"))
      : normalizeText(ts.stdout, "ts");
  const rsOut =
    rsDoc !== undefined
      ? JSON.stringify(normalizeDoc(rsDoc, "rs"))
      : normalizeText(rs.stdout, "rs");
  if (tsOut !== rsOut) {
    problems.push(
      `stdout differs:\n--- ts ---\n${tsOut.slice(0, 3000)}\n--- rs ---\n${rsOut.slice(0, 3000)}`,
    );
  }
  const tsErr = normalizeText(ts.stderr, "ts");
  const rsErr = normalizeText(rs.stderr, "rs");
  if (tsErr !== rsErr) {
    problems.push(
      `stderr differs:\n--- ts ---\n${tsErr.slice(0, 2000)}\n--- rs ---\n${rsErr.slice(0, 2000)}`,
    );
  }
  // Socket calls: compare method+params shape after normalization.
  const tsCalls = JSON.stringify(normalizeDoc(ts.calls, "ts"));
  const rsCalls = JSON.stringify(normalizeDoc(rs.calls, "rs"));
  if (tsCalls !== rsCalls) {
    problems.push(
      `socket calls differ:\n--- ts ---\n${tsCalls.slice(0, 2000)}\n--- rs ---\n${rsCalls.slice(0, 2000)}`,
    );
  }
  if (problems.length) {
    diffs.push(`${label}\n  ${problems.join("\n  ")}`);
    results.push({ label, ok: false });
    console.log(`DIFF ${label}`);
  } else {
    results.push({ label, ok: true });
    console.log(`ok   ${label}`);
  }
}

function tryJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

// --- dynamic id harvesting -----------------------------------------------------

// Volatile run/pane/workspace ids are random per side and cannot be
// shared literally; steps that need a created run id resolve `{rN}`
// per side from that side's own `scripts results` output (second pass
// below). `scripts logs` also accepts unique id prefixes.

// --- steps ---------------------------------------------------------------------

interface Step {
  label: string;
  argv: string[];
  stdin?: string;
  tui?: "registry" | "scripts";
  /** TS entrypoint override: "hook" runs src/hook.ts (separate entry). */
  tsScript?: "cli" | "hook";
}

interface EnvStep extends Step {
  env?: Record<string, string>;
}

const P = "proj-a"; // explicit --id keeps ids deterministic
const steps: Step[] = [];
const step = (label: string, argv: string[], extra: Partial<Step> = {}) =>
  steps.push({ label, argv, ...extra });

// meta / help / capability
step("help", ["help"]);
step("capability", ["capability"]);
step("unknown-command", ["frobnicate"]);
step("list-empty", ["list"]);
step("show-missing", ["show", "nope"]);
step("settings-no-sub", ["settings"]);

// register + registry CRUD
step("register-a", ["register", repoA, "--id", P, "--title", "Alpha Project"]);
step("register-b", ["register", repoB, "--id", "proj-b", "--title", "Beta Project"]);
step("register-dup-root", ["register", repoA, "--id", "proj-dup"]);
step("register-bad-id", ["register", repoC, "--id", "Bad Id!"]);
step("register-missing", ["register", "/nonexistent/path-xyz"]);
step("list", ["list"]);
step("list-all", ["list", "--all"]);
step("show-a", ["show", P]);
step("update-title", ["update", P, "--title", "Alpha Renamed"]);
step("update-pin", ["update", P, "--pinned"]);
step("update-archive", ["update", P, "--archived"]);
step("list-hides-archived", ["list"]);
step("unarchive", ["unarchive", P]);
step("pin", ["pin", P]);
step("unpin", ["unpin", P]);
step("repos-list-a", ["repos", "list", P]);
step("repos-add", ["repos", "add", P, "--path", repoC]);
step("repos-add-dup", ["repos", "add", P, "--path", repoA]);
step("repos-list-a2", ["repos", "list", P]);
step("repos-remove", ["repos", "remove", P, "--path", repoC]);
step("repos-remove-missing", ["repos", "remove", P, "--path", repoC]);
step("update-bad-flag", ["update", P, "--pinned", "--unpinned"]);

// settings
step("settings-get-empty", ["settings", "get", P]);
step("settings-set", [
  "settings",
  "set",
  P,
  "defaultScripts",
  '[{"name":"ds","command":"echo ds"}]',
]);
step("settings-get", ["settings", "get", P]);
step("settings-set-bad-key", ["settings", "set", P, "evilKey", "x"]);
step("settings-unset", ["settings", "unset", P, "defaultScripts"]);
step("settings-get-after-unset", ["settings", "get", P]);
step("settings-missing-project", ["settings", "get", "ghost"]);

// discover (snapshot panes carry repoA cwd)
step("discover", ["discover"]);

// scripts list: project target, bare repo path, unregistered repo, missing
step("scripts-list-a", ["scripts", "list", P]);
step("scripts-list-b", ["scripts", "list", "proj-b"]);
step("scripts-list-repo-path", ["scripts", "list", repoA]);
step("scripts-list-unregistered", ["scripts", "list", repoC]);
step("scripts-list-missing", ["scripts", "list", "ghost"]);
step("scripts-list-noarg", ["scripts", "list"]);

// scripts results/logs/stop over seeded runs
step("scripts-results", ["scripts", "results"]);
step("scripts-results-a", ["scripts", "results", P]);
step("scripts-results-b", ["scripts", "results", "proj-b"]);
step("scripts-logs-ok", ["scripts", "logs", "run-seed-ok"]);
step("scripts-logs-prefix", ["scripts", "logs", "run-seed-f"]);
step("scripts-logs-missing", ["scripts", "logs", "run-nope"]);
step("scripts-stop-live", ["scripts", "stop", "run-seed-live"]);
step("scripts-results-after-stop", ["scripts", "results"]);
step("scripts-stop-none", ["scripts", "stop", "proj-b"]);
step("scripts-tick", ["scripts", "tick"]);

// scripts run against the fake pane lifecycle
step("scripts-run-build", ["scripts", "run", P, "build"]);
step("scripts-run-test", ["scripts", "run", P, "test", "--repo", repoA]);
step("scripts-run-missing-script", ["scripts", "run", P, "nope"]);
step("scripts-run-missing-project", ["scripts", "run", "ghost", "build"]);
step("scripts-run-bad-shell", ["scripts", "run", P, "build", "--shell", "zsh"]);
step("scripts-results-final", ["scripts", "results", P]);
step("scripts-logs-new", ["scripts", "logs", "{r1}"]);

// hook: worktree.created mark → drained by next scripts call. TS hook is
// a separate entrypoint (`bun run src/hook.ts` per the manifest [[events]]
// command); the Rust binary exposes it as the `hook` subcommand.
const hookWorktree = JSON.stringify({
  event: "worktree.created",
  data: { type: "worktree_created", worktree: { path: repoC } },
});
const envSteps: EnvStep[] = [
  {
    label: "hook-worktree-created",
    argv: ["hook"],
    tsScript: "hook",
    env: {
      HERDR_PLUGIN_EVENT: "worktree.created",
      HERDR_PLUGIN_EVENT_JSON: hookWorktree,
    },
  },
  {
    label: "hook-other-event",
    argv: ["hook"],
    tsScript: "hook",
    env: {
      HERDR_PLUGIN_EVENT: "agent.started",
      HERDR_PLUGIN_EVENT_JSON: JSON.stringify({
        event: "agent.started",
        data: { type: "agent_started" },
      }),
    },
  },
  { label: "scripts-results-after-hook", argv: ["scripts", "results"] },
];

// TUI non-TTY fallbacks
step("tui-main-notty", ["tui", "main"], { tui: "registry" });
step("tui-open-notty", ["tui", "open"], { tui: "registry" });
step("tui-scripts-notty", ["tui-scripts", "main", P], { tui: "scripts" });
step("tui-scripts-repo-notty", ["tui-scripts", "main", repoA], { tui: "scripts" });
step("tui-scripts-unreg-notty", ["tui-scripts", "main", repoC], { tui: "scripts" });

// --- run -----------------------------------------------------------------------

async function main() {
  for (const side of ["ts", "rs"] as Side[]) {
    sides[side] = setupSide(side);
    fakes[side] = await startFakeProjectsHerdr(sides[side]);
  }
  console.log(`ts:  ${tsCli} @ ${tsCommit.slice(0, 10)}`);
  console.log(`rs:  ${rsBin}`);
  console.log(`sock ts=${sides.ts.socketPath} rs=${sides.rs.socketPath}`);
  console.log(`repos: A=${repoA} B=${repoB} C=${repoC}`);

  const allSteps: (Step | EnvStep)[] = [...steps, ...envSteps];
  const runOne = async (s: Step | EnvStep) => {
    if (onlyRe && !onlyRe.test(s.label)) return;
    const env = "env" in s ? s.env : undefined;
    const tsRes =
      s.tui === "registry"
        ? await runTsTui(tsTui, s.argv.slice(1))
        : s.tui === "scripts"
          ? await runTsTui(tsTuiScripts, s.argv.slice(1))
          : s.tsScript === "hook"
            ? await runTsFile(path.join(tsRoot, "plugins/projects/src/hook.ts"), [], env)
            : await runSide("ts", s.argv, { stdin: s.stdin, env });
    const rsRes = await runSide("rs", s.argv, { stdin: s.stdin, env });

    const tsJson = tryJson(tsRes.stdout);
    const rsJson = tryJson(rsRes.stdout);
    compare(s.label, tsRes, rsRes, tsJson, rsJson);
  };

  // Steps with {rN} placeholders need per-side argv resolution — run
  // them in a second pass, resolving each side's id from its own
  // `scripts results` output.
  for (const s of allSteps) {
    if (s.argv.some((a) => /^\{r\d+\}$/.test(a))) continue;
    await runOne(s);
  }
  for (const s of allSteps) {
    if (!s.argv.some((a) => /^\{r\d+\}$/.test(a))) continue;
    if (onlyRe && !onlyRe.test(s.label)) continue;
    const resolveFor = async (side: Side): Promise<string[]> => {
      const res = await runSide(side, ["scripts", "results", P]);
      const ids = [...res.stdout.matchAll(/"run_id":\s*"(run-[0-9a-z]{6,})"/g)]
        .map((x) => x[1] ?? "")
        .filter((v) => v !== "" && !v.startsWith("run-seed"));
      // {r1} = most recent (last) created run.
      const newest = ids[ids.length - 1] ?? "run-missing";
      return s.argv.map((a) => (a === "{r1}" ? newest : a));
    };
    const [tsArgv, rsArgv] = await Promise.all([resolveFor("ts"), resolveFor("rs")]);
    const tsRes = await runSide("ts", tsArgv);
    const rsRes = await runSide("rs", rsArgv);
    const tsJson = tryJson(tsRes.stdout);
    const rsJson = tryJson(rsRes.stdout);
    compare(s.label, tsRes, rsRes, tsJson, rsJson);
  }

  const passed = results.filter((r) => r.ok).length;
  console.log(`\n${passed}/${results.length} steps identical`);
  if (diffs.length) {
    console.log("\n===== DIFFS =====");
    for (const d of diffs) console.log(`\n### ${d}`);
  }
  if (!keepTmp) {
    // keep work dir on failure for debugging
    if (diffs.length === 0) rmSync(work, { recursive: true, force: true });
    else console.log(`work dir kept: ${work}`);
  } else {
    console.log(`work dir: ${work}`);
  }
  for (const side of ["ts", "rs"] as Side[]) await fakes[side]?.close();
  process.exit(diffs.length ? 1 : 0);
}

main().catch((e) => {
  console.error(e);
  process.exit(2);
});
