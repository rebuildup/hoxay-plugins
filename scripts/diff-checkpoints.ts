/**
 * TS↔Rust output-parity diff harness for rebuildup.checkpoints
 * (Issue #328).
 *
 * Modeled on scripts/diff-secrets.ts (#327) / diff-artifacts.ts (#325).
 * The TypeScript implementation is reconstructed on the fly: `git archive`
 * extracts `plugins/checkpoints` + `packages` at the pinned pre-removal
 * commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/checkpoints/src/cli.ts|hook.ts|tui.ts` and the
 * shipped `plugins/checkpoints/bin/checkpoints` against IDENTICAL
 * fixtures:
 *
 *   - per-side git repositories built with fixed author/committer
 *     identity and dates (repo1 full worktree state, repo2 second repo,
 *     repo3 shared by two panes, bare.git, plus a non-repo dir),
 *   - per-side `HERDR_PLUGIN_STATE_DIR` (state.json never compared —
 *     it is per-side by contract),
 *   - per-side fake herdr sockets: `session.snapshot` serves panes
 *     (cwd → the side's own repo paths) and one mutable agent
 *     (pane-1) whose status/seq the harness flips between hook
 *     deliveries; `pane.report_metadata` / `plugin.pane.open` calls
 *     are recorded for comparison.
 *
 * Every step's stdout AND stderr (exit code included) plus the fake
 * socket calls recorded during the step are compared after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile fields (ISO timestamps, report_metadata seq),
 *   - scrubbing tmp paths (repo dirs incl. realpath variants, socket
 *     dirs, state dirs, extracted TS root, the Rust binary),
 *   - normalizing checkpoint/group ids, repo_keys, and commit SHAs
 *     (random/time-derived per side — shape is contract, value is not),
 *   - normalizing runtime-specific transport/spawn/git error text.
 *
 * Dynamic ids: checkpoint/group ids are random per side, so steps
 * reference `{id}`/`{id2}`/…/`{grp}`/`{grp2}` placeholders resolved per
 * side from ids harvested (in first-appearance order) out of every
 * prior step's stdout+stderr. Creation order is identical on both
 * sides, so the Nth harvested id is the same logical checkpoint.
 *
 * Usage:
 *   bun scripts/diff-checkpoints.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/checkpoints/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/checkpoints-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { checkpointsBinary } from "../tests/helpers/checkpoints-bin";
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

// The commit that deleted plugins/checkpoints/src/cli.ts; its parent
// still has the full TS implementation. While the TS tree is still
// present (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/checkpoints/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "checkpoints-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/checkpoints (TS sources) + packages/* (shared TS deps:
  // git-core, herdr-client, tui for the non-TTY fallback import graph).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/checkpoints", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/checkpoints/src/cli.ts");
const tsHook = path.join(tsRoot, "plugins/checkpoints/src/hook.ts");
const tsTui = path.join(tsRoot, "plugins/checkpoints/src/tui.ts");
const rustBin = checkpointsBinary();

// --- git fixtures -----------------------------------------------------------
//
// Both sides get byte-identical repository CONTENT; paths differ (per-side
// tmp dirs) and are scrubbed. Commit dates/identity are fixed so fixture
// HEAD SHAs match where content allows; checkpoint commits embed
// per-side refs/ids and are normalized regardless.

const GIT_ENV = {
  GIT_AUTHOR_NAME: "diff-fixture",
  GIT_AUTHOR_EMAIL: "diff@example.invalid",
  GIT_COMMITTER_NAME: "diff-fixture",
  GIT_COMMITTER_EMAIL: "diff@example.invalid",
  GIT_AUTHOR_DATE: "2024-01-02T03:04:05Z",
  GIT_COMMITTER_DATE: "2024-01-02T03:04:05Z",
};

function run(cmd: string, cmdArgs: string[], cwd?: string): void {
  const out = spawnSync(cmd, cmdArgs, {
    cwd,
    encoding: "utf8",
    env: { ...process.env, ...GIT_ENV },
  });
  if (out.status !== 0) {
    throw new Error(`${cmd} ${cmdArgs.join(" ")} failed: ${out.stderr}`);
  }
}

function writeFile(p: string, content: string): void {
  mkdirSync(path.dirname(p), { recursive: true });
  writeFileSync(p, content);
}

interface RepoSpec {
  /** committed files: path → content */
  committed: Record<string, string>;
  /** worktree modifications after commit: path → content ("" deletes) */
  modified?: Record<string, string>;
  /** files staged after commit: path → content */
  staged?: Record<string, string>;
  /** untracked files: path → content */
  untracked?: Record<string, string>;
  /** .gitignore content */
  gitignore?: string;
  /** ignored files that must NOT be captured */
  ignored?: Record<string, string>;
}

function initRepo(dir: string, spec: RepoSpec): void {
  mkdirSync(dir, { recursive: true });
  run("git", ["init", "-b", "main"], dir);
  if (spec.gitignore !== undefined) writeFile(path.join(dir, ".gitignore"), spec.gitignore);
  for (const [rel, content] of Object.entries(spec.committed)) {
    writeFile(path.join(dir, rel), content);
  }
  run("git", ["add", "-A"], dir);
  run("git", ["commit", "-m", "fixture base"], dir);
  for (const [rel, content] of Object.entries(spec.staged ?? {})) {
    writeFile(path.join(dir, rel), content);
    run("git", ["add", rel], dir);
  }
  for (const [rel, content] of Object.entries(spec.modified ?? {})) {
    if (content === "") {
      rmSync(path.join(dir, rel), { force: true });
    } else {
      writeFile(path.join(dir, rel), content);
    }
  }
  for (const [rel, content] of Object.entries(spec.untracked ?? {})) {
    writeFile(path.join(dir, rel), content);
  }
  for (const [rel, content] of Object.entries(spec.ignored ?? {})) {
    writeFile(path.join(dir, rel), content);
  }
}

interface SideRepos {
  repo1: string;
  repo2: string;
  repo3: string;
  bare: string;
  other: string;
}

function buildRepos(base: string): SideRepos {
  const repos: SideRepos = {
    repo1: path.join(base, "repo1"),
    repo2: path.join(base, "repo2"),
    repo3: path.join(base, "repo3"),
    bare: path.join(base, "bare.git"),
    other: path.join(base, "other"),
  };
  initRepo(repos.repo1, {
    committed: {
      "a.txt": "alpha v1\n",
      "b.txt": "beta v1\n",
      "sub/c.txt": "gamma v1\n",
      "e.txt": "epsilon v1\n",
    },
    gitignore: "*.log\n",
    modified: {
      "a.txt": "alpha v2 — unstaged edit\n",
      "e.txt": "",
    },
    staged: {
      "b.txt": "beta v2 — staged edit\n",
      "sub/c.txt": "gamma v2 — staged edit\n",
    },
    untracked: {
      "d.txt": "delta — untracked\n",
      "sub/new.txt": "nested untracked\n",
    },
    ignored: {
      "debug.log": "must never be captured\n",
    },
  });
  initRepo(repos.repo2, {
    committed: { "r2.txt": "repo two base\n" },
    modified: { "r2.txt": "repo two modified\n" },
    untracked: { "r2-new.txt": "repo two untracked\n" },
  });
  initRepo(repos.repo3, {
    committed: { "r3.txt": "repo three base\n" },
    modified: { "r3.txt": "repo three modified\n" },
  });
  mkdirSync(repos.bare, { recursive: true });
  run("git", ["init", "--bare", "-b", "main", repos.bare]);
  // `other` exists but is not a git repository.
  mkdirSync(repos.other, { recursive: true });
  writeFile(path.join(repos.other, "plain.txt"), "not a repo\n");
  return repos;
}

// --- fake herdr sockets -----------------------------------------------------
//
// Per side: main socket + derived default/named-session sockets under
// that side's XDG_CONFIG_HOME. `session.snapshot` serves the pane/agent
// fixture below (pane cwds point at THIS side's repo dirs); the pane-1
// agent's status/seq is mutable so the harness can script
// working→idle transitions between hook deliveries.
// `pane.report_metadata` and `plugin.pane.open` are recorded for
// comparison; `session.snapshot` requests are not recorded (read-only,
// identical on both sides by construction).

interface FakeCall {
  method: string;
  params: unknown;
}

interface AgentState {
  status: string;
  seq: number;
}

interface FakeHerdr {
  socketPath: string;
  xdgHome: string;
  calls: FakeCall[];
  /** Flip the pane-1 agent status; bumps state_change_seq each call. */
  setAgentStatus: (paneId: string, status: string) => void;
  close: () => Promise<void>;
}

const AGENT_SESSION = {
  source: "diff-fixture",
  agent: "claude",
  kind: "session",
  value: "sess-fixture-1",
};

async function makeFakeHerdr(
  sockDir: string,
  xdgHome: string,
  repos: SideRepos,
): Promise<FakeHerdr> {
  const calls: FakeCall[] = [];
  const socketPath = path.join(sockDir, "herdr.sock");
  const xdgHerdr = path.join(xdgHome, "herdr");
  const defaultSocket = path.join(xdgHerdr, "herdr.sock");
  const sessionSocket = path.join(xdgHerdr, "sessions", "agents", "herdr.sock");
  mkdirSync(sockDir, { recursive: true });
  for (const p of [socketPath, defaultSocket, sessionSocket]) {
    mkdirSync(path.dirname(p), { recursive: true });
  }

  // Mutable agent table: only pane-1 carries an agent (the auto-capture
  // subject). seq bumps on every status flip — the generation guard
  // compares it against the seq recorded at hook time.
  const agents = new Map<string, AgentState>([["pane-1", { status: "working", seq: 1 }]]);

  const panes = [
    { pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1", cwd: repos.repo1, focused: true },
    { pane_id: "pane-2", workspace_id: "ws-1", tab_id: "tab-1", cwd: repos.repo2, focused: false },
    // Two panes share repo3 → restore must refuse (>=2 live panes).
    { pane_id: "pane-3", workspace_id: "ws-1", tab_id: "tab-2", cwd: repos.repo3, focused: false },
    { pane_id: "pane-4", workspace_id: "ws-1", tab_id: "tab-2", cwd: repos.repo3, focused: false },
    // Non-repo cwd → save discovery reports it as skipped.
    { pane_id: "pane-5", workspace_id: "ws-1", tab_id: "tab-2", cwd: repos.other, focused: false },
  ];

  const snapshotPayload = () => ({
    snapshot: {
      session: { name: "agents" },
      workspaces: [{ workspace_id: "ws-1", title: "ws" }],
      tabs: [
        { tab_id: "tab-1", workspace_id: "ws-1" },
        { tab_id: "tab-2", workspace_id: "ws-1" },
      ],
      panes,
      // agents is a Record keyed by pane_id (snapshot contract).
      agents: Object.fromEntries(
        [...agents.entries()].map(([pane_id, a]) => [
          pane_id,
          {
            pane_id,
            workspace_id: "ws-1",
            tab_id: panes.find((p) => p.pane_id === pane_id)?.tab_id,
            agent: "claude",
            agent_status: a.status,
            state_change_seq: a.seq,
            cwd: panes.find((p) => p.pane_id === pane_id)?.cwd,
            agent_session: AGENT_SESSION,
          },
        ]),
      ),
    },
  });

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
        let result: unknown = {};
        if (method === "session.snapshot") {
          result = snapshotPayload();
        } else if (method === "plugin.pane.open") {
          result = {
            type: "pane_opened",
            pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
          };
        }
        // Record every non-snapshot call (metadata tokens carry ids).
        if (method !== "session.snapshot") {
          calls.push({ method, params });
        }
        conn.write(`${JSON.stringify({ id: message.id, result })}\n`);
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
      const cur = agents.get(paneId) ?? { status, seq: 0 };
      agents.set(paneId, { status, seq: cur.seq + 1 });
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
  repos: SideRepos;
  xdgDir: string;
  /** plugin config fixture dirs by name */
  configs: Map<string, string>;
}

const CONFIG_FIXTURES: Array<{ name: string; content: string | null; create?: boolean }> = [
  { name: "valid", content: JSON.stringify({ timeoutMs: 30000 }, null, 2) },
  { name: "badjson", content: "{ this is not json" },
  { name: "missing", content: null, create: false },
];

function freshDirs(tag: string): SideDirs {
  const dir = mkdtempSync(path.join(tmpdir(), `checkpoints-diff-${tag}-`));
  const repos = buildRepos(dir);
  const configs = new Map<string, string>();
  for (const fix of CONFIG_FIXTURES) {
    const cfgDir = path.join(dir, `cfg-${fix.name}`);
    if (fix.create !== false) mkdirSync(cfgDir, { recursive: true });
    if (fix.content !== null) {
      writeFileSync(path.join(cfgDir, "config.json"), fix.content);
    }
    configs.set(fix.name, cfgDir);
  }
  // Default config dir: exists but empty (plugin defaults apply).
  const cfgMain = path.join(dir, "cfg-main");
  mkdirSync(cfgMain, { recursive: true });
  configs.set("main", cfgMain);
  return {
    stateDir: path.join(dir, "state"),
    repos,
    xdgDir: path.join(dir, "xdg"),
    configs,
  };
}

// --- normalization ----------------------------------------------------------

const VOLATILE_KEYS = new Set(["generated_at"]);
const ISO_TS = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/;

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
      ...Object.values(d.repos),
      ...Object.values(d.repos).map(safeRealpath),
      d.stateDir,
      d.xdgDir,
      ...[...d.configs.values()],
    ]),
    ...fakes.flatMap((f) => [path.dirname(f.socketPath), f.xdgHome, path.join(f.xdgHome, "herdr")]),
    ...extras,
  ];
  const scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
  scrubReplacements = scrubPaths.map((p) => [p, "<tmp>"] as [string, string]);
}

function safeRealpath(p: string): string {
  try {
    return realpathSync(p);
  } catch {
    return p;
  }
}

function scrubString(s: string): string {
  let out = s;
  for (const [from, to] of scrubReplacements) {
    if (out.includes(from)) out = out.split(from).join(to);
  }
  return (
    out
      // repo_key inside hidden refs / payload fields: sha256(canonical
      // repo_root)[:16] differs per side (repo paths differ).
      .replace(/checkpoints\/[0-9a-f]{16}\//g, "checkpoints/<repo_key>/")
      // group ids: grp-<base36 ms>-<8 hex>; checkpoint ids:
      // <base36 ms>-<8 hex>. Shape is contract; values are random.
      .replace(/\bgrp-[a-z0-9]+-[0-9a-f]{8}\b/g, "<grp>")
      // TUI plain-list prints group:${shortId} = first 8 chars
      // ("grp-" + 4 base36 chars) — normalize the short form too.
      .replace(/\bgrp-[a-z0-9]{4}\b/g, "<grp8>")
      .replace(/\b[a-z0-9]+-[0-9a-f]{8}\b/g, "<id>")
      // `git show` commit headers embed the capture wall-clock date.
      .replace(
        /Date: {3}(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) [A-Z][a-z]{2} +\d{1,2} \d{2}:\d{2}:\d{2} \d{4} [+-]\d{4}/g,
        "Date:   <date>",
      )
      // JS `String(err)` prefixes system errors with `Error: `; Rust
      // error text has no such prefix. Strip only before errno words.
      .replace(
        /\bError: (?=(?:connect|spawn|ENOENT|EACCES|EPERM|ECONNREFUSED|ETIMEDOUT|EISDIR|ENOTSOCK)\b)/g,
        "",
      )
      // Full commit SHAs are 40-hex; abbreviated blob ids appear in
      // `git diff` index lines.
      .replace(/\bindex [0-9a-f]{7,40}\.\.[0-9a-f]{7,40}\b/g, "index <sha>..<sha>")
      .replace(/\b[0-9a-f]{40}\b/g, "<sha>")
      // Usage/help strings name the invocation differently per runtime.
      .split("bun run src/cli.ts")
      .join("checkpoints")
      .split("bun run src/hook.ts")
      .join("checkpoints hook")
      .split("bun run src/tui.ts")
      .join("checkpoints tui")
      // Rust ClientError Display prefixes `io: `; node errors don't.
      .replace(/\bio: /g, "")
      // Transport error text is runtime-specific: node `connect ENOENT`
      // / `spawn ENOENT`, Rust `connect <endpoint>: No such file …`.
      .replace(/connect \S+?: No such file or directory \(os error \d+\)/g, "connect <err>")
      .replace(/ENOENT: no such file or directory, connect \S+/g, "connect <err>")
      .replace(/path must be shorter than SUN_LEN/g, "connect <err>")
      // `[ ^\s)]` keeps a trailing `)` (e.g. "(session unreachable: …)")
      // that `\S+` would swallow on the node side only.
      .replace(/connect ENOENT [^\s)]+/g, "connect <err>")
      .replace(/connect EINVAL [^\s)]+/g, "connect <err>")
      .replace(/spawn \S+ ENOENT/g, "spawn <err>")
      .replace(/ENOENT: no such file or directory, posix_spawn '\S*'/g, "spawn <err>")
      // Rust io error suffixes node doesn't emit.
      .replace(/No such file or directory \(os error \d+\)/g, "<io>")
      // JSON parse diagnostics differ per runtime.
      .replace(/is not valid JSON: .*/g, "is not valid JSON: <json-err>")
      // git error text may embed runtime-specific spawn detail.
      .replace(/failed to spawn git: .*/g, "spawn <err>")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS_EMBEDDED = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;

function normalize(value: unknown, key?: string): unknown {
  if (typeof value === "string") {
    if (key !== undefined && VOLATILE_KEYS.has(key)) return "<volatile>";
    // repo_key is a per-side hash of the canonical repo root.
    if (key === "repo_key") return "<repo_key>";
    // Transport-failure `kind` is runtime-specific: node leaks the
    // errno name (`ENOENT`, …) while the Rust port reports the generic
    // `pane_open_failed`. Contract kinds are snake_case and untouched.
    if (key === "kind" && (/^[A-Z][A-Z0-9_]*$/.test(value) || value === "pane_open_failed")) {
      return "<transport>";
    }
    if (ISO_TS.test(value)) return "<volatile>";
    return scrubString(value).replace(ISO_TS_EMBEDDED, "<volatile>");
  }
  if (typeof value === "number" && key === "seq") {
    // pane.report_metadata seq is wall-clock-derived per side.
    return "<volatile>";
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
    return stdout;
  }
}

function normalizeStdout(stdout: string): unknown {
  return normalize(parseJsonOrText(stdout));
}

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

function normalizeCalls(calls: FakeCall[]): unknown {
  return normalize(calls.map((c) => ({ method: c.method, params: c.params })));
}

// --- id harvesting ------------------------------------------------------------
//
// Checkpoint ids (`<base36>-<8hex>`) and group ids (`grp-<base36>-<8hex>`)
// are random per side. Steps reference `{id}`/`{id2}`/`{grp}` placeholders
// resolved per side from ids harvested in first-appearance order across
// every prior step's stdout+stderr. Both sides run identical steps, so
// the Nth harvested id is the same logical checkpoint on each side.

const ID_RE = /\b(?:grp-)?[a-z0-9]+-[0-9a-f]{8}\b/g;

interface IdHarvest {
  /** checkpoint ids in first-appearance order */
  ids: string[];
  /** group ids (grp-…) in first-appearance order */
  grps: string[];
  seen: Set<string>;
}

function freshHarvest(): IdHarvest {
  return { ids: [], grps: [], seen: new Set() };
}

function harvest(h: IdHarvest, text: string): void {
  for (const m of text.matchAll(ID_RE)) {
    const id = m[0];
    if (h.seen.has(id)) continue;
    h.seen.add(id);
    if (id.startsWith("grp-")) h.grps.push(id);
    else h.ids.push(id);
  }
}

function resolveIdPlaceholder(h: IdHarvest, token: string): string | undefined {
  const m = /^(id|grp)(\d*)$/.exec(token);
  if (!m) return undefined;
  const n = m[2] === "" ? 0 : Number(m[2]) - 1;
  const list = m[1] === "grp" ? h.grps : h.ids;
  return list[n];
}

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  steps: Step[];
}

const HOOK_WORKING = JSON.stringify({
  event: "pane_agent_status_changed",
  data: { type: "pane_agent_status_changed", pane_id: "pane-1", agent_status: "working" },
});
const HOOK_SNAKE = JSON.stringify({
  event: "pane_agent_status_changed",
  data: { pane_id: "pane-1", agent_status: "idle" },
});
const HOOK_CLOSED_1 = JSON.stringify({
  event: "pane_closed",
  data: { type: "pane_closed", pane_id: "pane-1" },
});
const HOOK_CLOSED_2 = JSON.stringify({
  event: "pane.closed",
  data: { type: "pane_closed", pane_id: "pane-2" },
});
const HOOK_BOGUS = "{ this is not json";
const TUI_CTX = JSON.stringify({
  workspace_id: "ws-1",
  tab_id: "tab-1",
  focused_pane_id: "pane-1",
  focused_pane: { pane_id: "pane-1", cwd: "{repo1}" },
  cwd: "{repo1}",
});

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
      { rs: ["bogus"] },
      { rs: ["capability", "extra"] },
      { rs: ["create"] },
      { rs: ["create", "--repo"] },
      { rs: ["create", "--repo", "{repo1}", "pane-1"] },
      { rs: ["list", "--bogus-flag"] },
      { rs: ["list", "--limit", "abc"] },
      { rs: ["list", "--limit", "0"] },
      { rs: ["show"] },
      { rs: ["show", "no-such-id"] },
      { rs: ["diff"] },
      { rs: ["diff", "{id}"] },
      { rs: ["plan"] },
      { rs: ["restore"] },
      { rs: ["restore-group"] },
      { rs: ["delete"] },
      { rs: ["gc", "--bogus"] },
      { rs: ["prune", "--bogus"] },
      { rs: ["save", "--bogus"] },
      { rs: ["list", "--timeout", "abc"] },
      { rs: ["list", "--socket", "{missingSock}"] },
      { rs: ["list", "--session", "agents", "--socket", "{sock}"] },
    ],
  },
  {
    name: "capability-config",
    steps: [
      { rs: ["capability"] },
      { rs: ["list"] },
      { rs: ["list", "--no-drain"] },
      { rs: ["capability"], env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:valid}" } },
      { rs: ["list"], env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:valid}" } },
      { rs: ["capability"], env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:badjson}" } },
      { rs: ["capability"], env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:missing}" } },
    ],
  },
  {
    name: "create",
    steps: [
      // Explicit --repo: no socket needed.
      { rs: ["create", "--repo", "{repo1}"] },
      { rs: ["create", "--repo", "{repo1}", "--label", "wip label"] },
      { rs: ["create", "--repo", "{repo1}", "--auto"] },
      // Pane positional → session snapshot → pane cwd → repo.
      { rs: ["create", "pane-1"] },
      // HERDR_PANE_ID env target.
      { rs: ["create"], env: { HERDR_PANE_ID: "pane-2" } },
      { rs: ["create", "--repo", "{repo2}", "--label", "second repo"] },
      // Shared-worktree repo (pane-3 + pane-4) — create itself is fine.
      { rs: ["create", "--repo", "{repo3}"] },
      // Plugin-context focused pane fallback.
      { rs: ["create"], env: { HERDR_PLUGIN_CONTEXT_JSON: TUI_CTX } },
      // Error surface: bare repo, non-repo, missing dir.
      { rs: ["create", "--repo", "{bare}"] },
      { rs: ["create", "--repo", "{other}"] },
      { rs: ["create", "--repo", "{missingDir}"] },
      { rs: ["create", "--repo", "{repo1}", "--timeout", "5000"] },
      // Unknown pane id → pane_not_found.
      { rs: ["create", "pane-99"] },
      // Unreachable session for pane resolution.
      { rs: ["create", "pane-1"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
    ],
  },
  {
    name: "list-show-diff-plan",
    steps: [
      { rs: ["list"] },
      { rs: ["list", "--limit", "3"] },
      { rs: ["list", "--repo", "{repo1}"] },
      { rs: ["list", "--repo", "{repo2}"] },
      { rs: ["list", "--repo", "{repo3}"] },
      { rs: ["list", "--repo", "{other}"] },
      { rs: ["list", "--group", "{grp}"] },
      { rs: ["show", "{id}"] },
      { rs: ["show", "{id2}", "--max-bytes", "100"] },
      { rs: ["show", "{id3}", "--max-bytes", "64"] },
      { rs: ["diff", "{id}", "HEAD"] },
      { rs: ["diff", "HEAD", "{id}"] },
      { rs: ["diff", "{id}", "{id2}"] },
      { rs: ["diff", "{id}", "{id}"] },
      { rs: ["diff", "{id}", "bogus-side"] },
      { rs: ["plan", "{id}"] },
      { rs: ["plan", "{id2}"] },
      // --repo selects another worktree of the SAME repository; repo2
      // is a different repository → honest error.
      { rs: ["plan", "{id}", "--repo", "{repo2}"] },
      { rs: ["plan", "{id}", "--repo", "{repo1}"] },
      { rs: ["list", "--socket", "{sock}"] },
    ],
  },
  {
    name: "save-groups",
    steps: [
      // Explicit multi-repo save → shared group id.
      { rs: ["save", "--repo", "{repo1}", "--repo", "{repo2}", "--label", "grp-a"] },
      // Live discovery across all session pane repos (pane-5 skipped).
      { rs: ["save"] },
      // Pane-targeted save (repo3 — shared worktree is fine for save).
      { rs: ["save", "--pane", "pane-3"] },
      // Pane positional alias.
      { rs: ["save", "pane-4"] },
      // Mixed success/failure: one bad repo among good ones.
      { rs: ["save", "--repo", "{repo1}", "--repo", "{other}", "--repo", "{missingDir}"] },
      // All-failing save → ok:false.
      { rs: ["save", "--repo", "{other}"] },
      // Discovery with unreachable session.
      { rs: ["save"], env: { HERDR_SOCKET_PATH: "{missingSock}" } },
      { rs: ["list", "--group", "{grp}"] },
      { rs: ["list", "--group", "{grp2}"] },
      { rs: ["list", "--group", "{grp3}"] },
      { rs: ["list", "--group", "grp-nonexistent"] },
    ],
  },
];

// --- imperative scenarios -----------------------------------------------------
//
// The hook→drain chain needs the fake agent flipped BETWEEN steps, so it
// runs outside the declarative scenario list. Both fakes are flipped
// identically; harvested ids stay aligned because both sides capture
// the same number of auto checkpoints in the same order.

type Flip = "setAgent:idle" | "setAgent:working";

async function runAutoCaptureScenario(): Promise<void> {
  const sc = "auto-capture";
  const steps: Array<{ step: Step; before?: Flip; env?: Record<string, string> }> = [
    // First status ever seen = working → last_status only, no pending.
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed") },
    // Flip to idle (seq bumps) → hook sees working→idle → pending mark.
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed"), before: "setAgent:idle" },
    // Any CLI invocation drains: `list` captures the auto checkpoint.
    { step: { rs: ["list"] } },
    { step: { rs: ["list", "--no-drain"] } },
    // Second cycle: working again, then idle → another pending mark →
    // `show` drains it.
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed"), before: "setAgent:working" },
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed"), before: "setAgent:idle" },
    { step: { rs: ["show", "{id}"] } },
    // pane.closed drops the pane's marks: pending → closed → drain noop.
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed"), before: "setAgent:working" },
    { step: hookStep(HOOK_WORKING, "pane.agent_status_changed"), before: "setAgent:idle" },
    { step: hookStep(HOOK_CLOSED_1, "pane.closed") },
    { step: { rs: ["list"] } },
    // Snake_case envelope event name normalization (no HERDR_PLUGIN_EVENT).
    { step: hookStep(HOOK_SNAKE), before: "setAgent:working" },
    { step: hookStep(HOOK_SNAKE), before: "setAgent:idle" },
    { step: { rs: ["list", "--limit", "1"] } },
    // Robustness: bad JSON, missing env, unknown event, unreachable
    // session (mark simply not recorded), pane.closed without snapshot.
    { step: hookStep(HOOK_BOGUS, "pane.agent_status_changed") },
    { step: { rs: ["hook"], ts: [], tsScript: "hook" } },
    {
      step: hookStep(
        JSON.stringify({ event: "workspace_created", data: { pane_id: "pane-1" } }),
        "workspace.created",
      ),
    },
    {
      step: {
        ...hookStep(HOOK_WORKING, "pane.agent_status_changed"),
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    },
    { step: { rs: ["list"] } },
    // pane.closed needs no snapshot — works even unreachable.
    {
      step: {
        ...hookStep(HOOK_CLOSED_2, "pane.closed"),
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    },
    { step: { rs: ["list"] } },
  ];
  for (const [i, s] of steps.entries()) {
    const step: Step = { ...s.step, env: { ...(s.step.env ?? {}), ...(s.env ?? {}) } };
    const beforeFn =
      s.before === undefined
        ? undefined
        : (fs: FakeHerdr[]) => {
            for (const f of fs) {
              f.setAgentStatus("pane-1", s.before === "setAgent:idle" ? "idle" : "working");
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
        HERDR_TUI_CWD: "{repo2}",
      },
    }),
    // Unreachable explicit socket → transport error, honest failure.
    tui("open", { env: { HERDR_SOCKET_PATH: "{missingSock}" } }),
    // No explicit socket → derived default socket under XDG (the fake
    // serves it) — resolution fallback parity.
    tui("open", { envUnset: ["HERDR_SOCKET_PATH"] }),
  ];
  for (const [i, step] of steps.entries()) {
    await runStep(sc, i, step);
  }
}

async function runRestoreScenario(): Promise<void> {
  const sc = "restore";
  const steps: Step[] = [
    // repo3's checkpoint ({id7} = 7th created id) is shared by pane-3
    // and pane-4 → restore refuses without --force.
    { rs: ["restore", "{id7}"] },
    { rs: ["restore", "{id7}", "--force"] },
    // repo1's oldest checkpoint restores cleanly (single sharing pane).
    { rs: ["restore", "{id1}"] },
    { rs: ["restore", "{id1}", "--force"] },
    // --repo must belong to the checkpoint's recorded repository.
    { rs: ["restore", "{id1}", "--repo", "{repo2}"] },
    { rs: ["restore", "{id1}", "--repo", "{repo1}"] },
    { rs: ["restore", "no-such-checkpoint"] },
    // restore-group: {grp} = repo1+repo2 (full success); {grp2} =
    // repo1+repo2+repo3 discovery save (repo3 member fails → partial).
    { rs: ["restore-group", "{grp}"] },
    { rs: ["restore-group", "{grp2}"] },
    { rs: ["restore-group", "{grp2}", "--force"] },
    { rs: ["restore-group", "{grp3}"] },
    { rs: ["restore-group", "grp-nonexistent"] },
    // Post-restore state is visible to reads.
    { rs: ["list"] },
    { rs: ["diff", "{id1}", "HEAD"] },
  ];
  for (const [i, step] of steps.entries()) {
    await runStep(sc, i, step);
  }
}

async function runDeleteScenario(): Promise<void> {
  const sc = "delete";
  const steps: Step[] = [
    // {id3} = repo1 `--auto` kind checkpoint created in scenario 3.
    { rs: ["delete", "{id3}"] },
    { rs: ["show", "{id3}"] },
    { rs: ["delete", "{id3}"] },
    { rs: ["delete", "no-such-checkpoint"] },
    { rs: ["delete", "{grp}"] },
    { rs: ["list", "--repo", "{repo1}"] },
  ];
  for (const [i, step] of steps.entries()) {
    await runStep(sc, i, step);
  }
}

async function runRetentionScenario(): Promise<void> {
  const sc = "retention";
  const steps: Step[] = [
    { rs: ["gc", "--dry-run"] },
    { rs: ["gc", "--dry-run", "--repo", "{repo1}"] },
    { rs: ["gc", "--dry-run", "--max-count", "1"] },
    // Non-repo target → unreachable_repos honesty.
    { rs: ["gc", "--repo", "{other}"] },
    // Real retention: keep only the newest repo1 entry.
    { rs: ["gc", "--repo", "{repo1}", "--max-count", "1"] },
    { rs: ["gc"] },
    { rs: ["prune", "--dry-run"] },
    { rs: ["prune", "--repo", "{repo1}"] },
    { rs: ["prune"] },
    { rs: ["prune", "--repo", "{other}"] },
    { rs: ["list"] },
    { rs: ["list", "--repo", "{repo1}"] },
    // repo1's oldest entries were collected above.
    { rs: ["show", "{id1}"] },
    { rs: ["show", "{id9}"] },
  ];
  for (const [i, step] of steps.entries()) {
    await runStep(sc, i, step);
  }
}

// --- runner -----------------------------------------------------------------

const tsDirs = freshDirs("ts");
const rsDirs = freshDirs("rs");
const missingSock = path.join(work, "no-such-herdr.sock");
const missingDir = path.join(work, "no-such-dir");
const tsFake = await makeFakeHerdr(path.join(work, "fake-ts"), tsDirs.xdgDir, tsDirs.repos);
const rsFake = await makeFakeHerdr(path.join(work, "fake-rs"), rsDirs.xdgDir, rsDirs.repos);
const fakes = [tsFake, rsFake];
scrubPathsInit([tsDirs, rsDirs], fakes, [missingSock, missingDir]);

const tsIds = freshHarvest();
const rsIds = freshHarvest();

function cfgPath(dirs: SideDirs, name: string): string {
  const p = dirs.configs.get(name);
  if (!p) throw new Error(`unknown config fixture: ${name}`);
  return p;
}

function sideEnv(dirs: SideDirs, fake: FakeHerdr): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    XDG_CONFIG_HOME: dirs.xdgDir,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
    HERDR_PLUGIN_CONFIG_DIR: cfgPath(dirs, "main"),
  });
}

function resolvePlaceholders(
  value: string,
  fake: FakeHerdr,
  repos: SideRepos,
  dirs: SideDirs,
  harvest: IdHarvest,
): string {
  let out = value
    .replaceAll("{sock}", fake.socketPath)
    .replaceAll("{missingSock}", missingSock)
    .replaceAll("{missingDir}", missingDir)
    .replaceAll("{repo1}", repos.repo1)
    .replaceAll("{repo2}", repos.repo2)
    .replaceAll("{repo3}", repos.repo3)
    .replaceAll("{bare}", repos.bare)
    .replaceAll("{other}", repos.other)
    .replace(/\{cfg:(\w+)\}/g, (_, name) => cfgPath(dirs, name));
  out = out.replace(/\{(id\d*|grp\d*)\}/g, (whole, token) => {
    const resolved = resolveIdPlaceholder(harvest, token);
    return resolved ?? whole;
  });
  return out;
}

function applyStepEnv(
  base: Record<string, string>,
  step: Step,
  fake: FakeHerdr,
  repos: SideRepos,
  dirs: SideDirs,
  harvest: IdHarvest,
): Record<string, string> {
  const env = { ...base };
  for (const key of step.envUnset ?? []) delete env[key];
  if (step.env) {
    for (const [k, v] of Object.entries(step.env)) {
      env[k] = resolvePlaceholders(v, fake, repos, dirs, harvest);
    }
  }
  return env;
}

function resolveArgs(
  argv: string[],
  fake: FakeHerdr,
  repos: SideRepos,
  dirs: SideDirs,
  harvest: IdHarvest,
): string[] {
  return argv.map((a) => resolvePlaceholders(a, fake, repos, dirs, harvest));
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
    rs: resolveArgs(step.rs, tsFake, tsDirs.repos, tsDirs, tsIds),
    ts: step.ts ? resolveArgs(step.ts, tsFake, tsDirs.repos, tsDirs, tsIds) : undefined,
  };
  const rsStep: Step = {
    ...step,
    rs: resolveArgs(step.rs, rsFake, rsDirs.repos, rsDirs, rsIds),
    ts: step.ts ? resolveArgs(step.ts, rsFake, rsDirs.repos, rsDirs, rsIds) : undefined,
  };
  const tsCallsBefore = tsFake.calls.length;
  const rsCallsBefore = rsFake.calls.length;
  // cwd: repo1 — commands that resolve repos from cwd behave identically.
  const [ts, rs] = await Promise.all([
    runTs(
      tsStep,
      applyStepEnv(sideEnv(tsDirs, tsFake), tsStep, tsFake, tsDirs.repos, tsDirs, tsIds),
      tsDirs.repos.repo1,
    ),
    runRust(
      rsStep,
      applyStepEnv(sideEnv(rsDirs, rsFake), rsStep, rsFake, rsDirs.repos, rsDirs, rsIds),
      rsDirs.repos.repo1,
    ),
  ]);
  // Harvest newly-seen ids from BOTH sides' outputs (order of first
  // appearance is identical by construction).
  harvest(tsIds, `${ts.stdout}\n${ts.stderr}`);
  harvest(rsIds, `${rs.stdout}\n${rs.stderr}`);

  comparisons += 1;
  const label = `${scName}#${index + 1} ${step.rs.join(" ")}`;
  const tsNormDoc = {
    status: ts.status,
    stdout: normalizeStdout(ts.stdout),
    stderr: normalizeStderr(ts.stderr),
    calls: normalizeCalls(tsFake.calls.slice(tsCallsBefore)),
  };
  const rsNormDoc = {
    status: rs.status,
    stdout: normalizeStdout(rs.stdout),
    stderr: normalizeStderr(rs.stderr),
    calls: normalizeCalls(rsFake.calls.slice(rsCallsBefore)),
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
  await runAutoCaptureScenario();
  await runTuiScenario();
  await runRestoreScenario();
  await runDeleteScenario();
  await runRetentionScenario();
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
