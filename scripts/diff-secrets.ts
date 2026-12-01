/**
 * TS↔Rust output-parity diff harness for rebuildup.secrets (Issue #327).
 *
 * Modeled on scripts/diff-artifacts.ts (#325) / diff-controls.ts (#324).
 * The TypeScript implementation is reconstructed on the fly: `git archive`
 * extracts `plugins/secrets` + `packages` at the pinned pre-removal
 * commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/secrets/src/cli.ts` (or `src/tui.ts` for the
 * non-TTY fallback step) and the shipped `plugins/secrets/bin/secrets`
 * against IDENTICAL fixtures:
 *
 *   - per-side `config.json` under HERDR_PLUGIN_CONFIG_DIR (same
 *     bindings incl. invalid/duplicate/unprojected declarations),
 *   - one shared stub `infisical` CLI on PATH (`--infisical-bin` is
 *     exercised separately in the contract suite): known secret names
 *     return deterministic fake values, `*UNREACHABLE*`/`*NOAUTH*`/
 *     `*BROKEN*`/`*MISSING*` names exercise every ResolveStatus,
 *   - per-side fake herdr sockets (surface-create methods recorded for
 *     `inject` comparison; env values are fake fixture strings, never
 *     real secrets — ADR-0027 boundary preserved).
 *
 * Every command's stdout AND stderr (exit code included) is compared
 * after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile fields (generated_at ISO dates),
 *   - scrubbing tmp paths (config/state dirs, socket dirs, extracted TS
 *     root, the stub bin dir, the Rust binary path, per-side `run`
 *     output files),
 *   - normalizing runtime-specific transport/spawn error text.
 *
 * Documented intentional divergences (normalized on both sides):
 *   - `usage`/hint strings name the invocation: TS prints
 *     `bun run src/cli.ts …`, the native binary prints `secrets …`.
 *   - Transport error text: node `connect ENOENT` vs Rust `io: …`.
 *   - `run` child stdio is inherited by contract (ADR-0027): the wrapped
 *     command's stdout/stderr are NOT captured. Success steps therefore
 *     write a marker file (`{out}` placeholder, per-side path) whose
 *     content is folded into the comparison; failure envelopes on the
 *     secrets process's own stderr ARE captured and compared.
 *
 * Usage:
 *   bun scripts/diff-secrets.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/secrets/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/secrets-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { secretsBinary } from "../tests/helpers/secrets-bin";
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

// The commit that deleted plugins/secrets/src/cli.ts; its parent still
// has the full TS implementation. While the TS tree is still present
// (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/secrets/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "secrets-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/secrets (TS sources) + packages/* (shared TS deps:
  // herdr-client socket/target for inject + open, tui for the
  // non-TTY fallback import graph).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/secrets", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/secrets/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/secrets/src/tui.ts");
const rustBin = secretsBinary();

// --- stub infisical CLI (shared by both sides via PATH) ---------------------

const FAKE_VALUE = "fake-secret-value-160-do-not-leak";
const stubBinDir = path.join(work, "stub-bin");
mkdirSync(stubBinDir, { recursive: true });
const stubPath = path.join(stubBinDir, "infisical");
writeFileSync(
  stubPath,
  `#!/bin/sh
# fake infisical for diff-secrets — never emits real secrets
if [ "$1" = "--version" ]; then echo "infisical version 0.0.0-fake"; exit 0; fi
# args: secrets get <name> --env ... --path ... --projectId ... --domain ... -o json --silent
name="$3"
case "$name" in
  *UNREACHABLE*) echo "connect ECONNREFUSED 10.0.0.1:443" >&2; exit 7 ;;
  *NOAUTH*) echo "error: 401 unauthorized: invalid token" >&2; exit 8 ;;
  *BROKEN*) exit 3 ;;
  *MISSING*) printf '[{"secretKey":"%s","secretValue":"*not found*"}]' "$name"; exit 0 ;;
  *) printf '[{"secretKey":"%s","secretValue":"${FAKE_VALUE}-%s"}]' "$name" "$name"; exit 0 ;;
esac
`,
);
chmodSync(stubPath, 0o755);

// --- config fixtures (identical per side) ------------------------------------

interface ConfigFixture {
  /** config dir path per side is created lazily; content written upfront. */
  name: string;
  content: string | null; // null = empty dir (for --init)
  /** create the dir upfront (default true); `missing` stays absent. */
  create?: boolean;
}

const MAIN_BINDINGS = [
  { name: "alpha", env: "ALPHA_KEY", ref: "infisical:dev:/:ALPHA_SECRET" },
  { name: "beta", env: "BETA_KEY", ref: "infisical:dev:/team:BETA_SECRET" },
  { name: "missing", env: "MISSING_KEY", ref: "infisical:dev:/:MISSING_SECRET" },
  { name: "unreachable", env: "UNREACH_KEY", ref: "infisical:dev:/:UNREACHABLE_SECRET" },
  { name: "noauth", env: "NOAUTH_KEY", ref: "infisical:dev:/:NOAUTH_SECRET" },
  { name: "broken", env: "BROKEN_KEY", ref: "infisical:dev:/:BROKEN_SECRET" },
  { name: "bad-env", env: "HERDR_X", ref: "infisical:dev:/:BAD" },
  { name: "bad-ref", env: "BADREF_KEY", ref: "op://vault/item/field" },
  { name: "dup-a", env: "DUP_KEY", ref: "infisical:dev:/:DUP_A" },
  { name: "dup-b", env: "DUP_KEY", ref: "infisical:dev:/:DUP_B" },
];

const CONFIG_FIXTURES: ConfigFixture[] = [
  {
    name: "main",
    content: JSON.stringify(
      {
        infisical: { domain: "https://infisical.test/api", projectId: "proj-test" },
        bindings: MAIN_BINDINGS,
      },
      null,
      2,
    ),
  },
  {
    name: "nodomain",
    content: JSON.stringify({ infisical: {}, bindings: [] }, null, 2),
  },
  {
    name: "noproj",
    content: JSON.stringify(
      {
        infisical: { domain: "https://infisical.test/api" },
        bindings: [{ name: "solo", env: "SOLO_KEY", ref: "infisical:dev:/:SOLO" }],
      },
      null,
      2,
    ),
  },
  { name: "badjson", content: "{ this is not json" },
  { name: "init", content: null },
  // `missing`: HERDR_PLUGIN_CONFIG_DIR points at a dir that does not
  // exist at all → empty config, no warning.
  { name: "missing", content: null, create: false },
];

// --- fake herdr sockets -------------------------------------------------------
//
// Per side: main socket + derived default/named-session sockets under that
// side's XDG_CONFIG_HOME (same triple as diff-artifacts). Surface-create
// methods return deterministic ids and are recorded for comparison —
// `inject` forwards the resolved env map verbatim, so the recorded
// params prove values reached ONLY the wire params (never stdout).

interface FakeCall {
  method: string;
  params: unknown;
}

interface FakeHerdr {
  socketPath: string;
  sessionSocket: string;
  defaultSocket: string;
  xdgHome: string;
  calls: FakeCall[];
  close: () => Promise<void>;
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
          result = { snapshot: { session: { name: "test-session" }, panes: [], agents: {} } };
        } else if (method === "workspace.create") {
          result = {
            workspace: { workspace_id: "ws-new-1" },
            tab: { tab_id: "tab-new-1", workspace_id: "ws-new-1" },
            root_pane: { pane_id: "pane-new-1", workspace_id: "ws-new-1" },
          };
        } else if (method === "tab.create") {
          const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
          result = {
            tab: { tab_id: "tab-new-2", workspace_id: ws },
            root_pane: { pane_id: "pane-new-2", workspace_id: ws },
          };
        } else if (method === "pane.split") {
          const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
          result = { pane: { pane_id: "pane-new-3", workspace_id: ws } };
        } else if (method === "plugin.pane.open") {
          result = { type: "pane_opened", pane: { pane_id: "pane-tui-1" } };
        }
        // Record every non-snapshot call (surface creates carry env).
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
    sessionSocket,
    defaultSocket,
    xdgHome,
    calls,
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
  /** argv for the Rust binary */
  rs: string[];
  /** argv for `bun <tsScript> ...` (defaults to rs argv on cli.ts) */
  ts?: string[] | undefined;
  /** TS entry script (default cli.ts; the non-TTY fallback uses tui.ts) */
  tsScript?: "cli" | "tui";
  /** stdin payload written to both children (default: none/closed) */
  stdinData?: string;
  /** extra env merged into both sides (e.g. HERDR_SESSION, bad socket) */
  env?: Record<string, string>;
  /** env keys removed for this step on both sides */
  envUnset?: string[];
}

async function runProc(
  cmd: string[],
  env: Record<string, string>,
  stdinData: string | undefined,
): Promise<RunResult> {
  const proc = Bun.spawn(cmd, {
    env,
    stdout: "pipe",
    stderr: "pipe",
    stdin: stdinData === undefined ? "ignore" : "pipe",
  });
  if (stdinData !== undefined && proc.stdin) {
    proc.stdin.write(stdinData);
    proc.stdin.end();
  }
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

function runTs(step: Step, env: Record<string, string>): Promise<RunResult> {
  const script = step.tsScript === "tui" ? tsTui : tsCli;
  const argv = step.ts ?? step.rs;
  return runProc(["bun", script, ...argv], env, step.stdinData);
}
function runRust(step: Step, env: Record<string, string>): Promise<RunResult> {
  return runProc([rustBin, ...step.rs], env, step.stdinData);
}

interface SideDirs {
  stateDir: string;
  /** config fixture name → dir */
  configs: Map<string, string>;
  xdgDir: string;
}

function freshDirs(tag: string): SideDirs {
  const dir = mkdtempSync(path.join(tmpdir(), `secrets-diff-${tag}-`));
  const configs = new Map<string, string>();
  for (const fix of CONFIG_FIXTURES) {
    const cfgDir = path.join(dir, `cfg-${fix.name}`);
    if (fix.create !== false) mkdirSync(cfgDir, { recursive: true });
    if (fix.content !== null) {
      writeFileSync(path.join(cfgDir, "config.json"), fix.content);
    }
    configs.set(fix.name, cfgDir);
  }
  return {
    stateDir: path.join(dir, "state"),
    configs,
    xdgDir: path.join(dir, "xdg"),
  };
}

// --- normalization ----------------------------------------------------------

const VOLATILE_KEYS = new Set(["generated_at"]);
const ISO_TS = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/;

let scrubPaths: string[] = [];
let scrubReplacements: [string, string][] = [];
function scrubPathsInit(tsDirs: SideDirs, rsDirs: SideDirs, fakes: FakeHerdr[]) {
  const candidates = [
    tsRoot,
    safeRealpath(tsRoot),
    tsCli,
    tsTui,
    rustBin,
    safeRealpath(rustBin),
    stubBinDir,
    stubPath,
    ...[...tsDirs.configs.values(), ...rsDirs.configs.values()],
    tsDirs.stateDir,
    rsDirs.stateDir,
    tsDirs.xdgDir,
    rsDirs.xdgDir,
    ...fakes.flatMap((f) => [path.dirname(f.socketPath), f.xdgHome, path.join(f.xdgHome, "herdr")]),
  ];
  scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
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
      // Usage/help/fallback strings name the CLI invocation: TS prints
      // `bun run src/cli.ts …` / `bun <tmp>/…/src/cli.ts …`, the shipped
      // binary prints `secrets …`.
      .split("bun run src/cli.ts")
      .join("secrets")
      .split("bun run src/tui.ts")
      .join("secrets tui")
      .split("bun <tmp>/plugins/secrets/src/cli.ts")
      .join("secrets")
      .split("bun <tmp>/plugins/secrets/src/tui.ts")
      .join("secrets tui")
      // Rust ClientError Display prefixes `io: `; node errors don't.
      .replace(/\bio: /g, "")
      // Spawn/provider-launch error text is runtime-specific:
      // node `posix_spawn '<bin>'` / `spawn <bin> ENOENT`, Rust io errors.
      .replace(/ENOENT: no such file or directory, posix_spawn '\S*'/g, "spawn <err>")
      .replace(/failed to spawn infisical CLI: .*/g, "spawn <err>")
      // Rust connect failure: `connect <endpoint>: No such file or
      // directory (os error 2)`; node: `connect ENOENT <path>`.
      .replace(/connect \S+?: No such file or directory \(os error 2\)/g, "connect <err>")
      .replace(/ENOENT: no such file or directory, connect \S+/g, "connect <err>")
      .replace(/path must be shorter than SUN_LEN/g, "connect <err>")
      // Any remaining bare io error is the provider-spawn path.
      .replace(/No such file or directory \(os error 2\)/g, "spawn <err>")
      // JSON parse diagnostics differ per runtime (bun JSON Parse error
      // vs serde line/column) — the "not valid JSON" framing is contract.
      .replace(/is not valid JSON: .*/g, "is not valid JSON: <json-err>")
      // Transport error text is runtime-specific, not contract:
      // node reports `connect ENOENT <path>` / `spawn <bin> ENOENT`,
      // Rust reports `io: …`. The structured `kind:` is what callers
      // branch on (normalized separately in makeNormalizer).
      .replace(/connect ENOENT \S+/g, "connect <err>")
      .replace(/connect EINVAL \S+/g, "connect <err>")
      .replace(/spawn \S+ ENOENT/g, "spawn <err>")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

const ISO_TS_EMBEDDED = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;

function makeNormalizer() {
  function normalize(value: unknown, key?: string): unknown {
    if (typeof value === "string") {
      if (key !== undefined && VOLATILE_KEYS.has(key)) return "<volatile>";
      // Transport-failure `kind` is runtime-specific: node leaks the
      // errno name (`ENOENT`, …) while the Rust port reports the generic
      // `pane_open_failed`. Contract kinds are snake_case and untouched.
      if (key === "kind" && (/^[A-Z][A-Z0-9_]*$/.test(value) || value === "pane_open_failed")) {
        return "<transport>";
      }
      if (ISO_TS.test(value)) return "<volatile>";
      return scrubString(value).replace(ISO_TS_EMBEDDED, "<volatile>");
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
        // `command_metadata` #263, `cli.cached_at` detect-cache
        // timestamp) postdate the pinned TS snapshot; covered by
        // dedicated contract tests.
        if (k === "build" || k === "command_metadata" || k === "cached_at") continue;
        out[scrubString(k)] = normalize(src[k], k);
      }
      return out;
    }
    return value;
  }
  return {
    normalizeStdout: (stdout: string): unknown => normalize(parseJsonOrText(stdout)),
    normalizeStderr: (stderr: string): unknown => normalizeStderrText(stderr, normalize),
    normalizeCalls: (calls: FakeCall[]): unknown =>
      normalize(calls.map((c) => ({ method: c.method, params: c.params }))),
  };
}

function parseJsonOrText(stdout: string): unknown {
  try {
    return JSON.parse(stdout);
  } catch {
    return stdout;
  }
}

function normalizeStderrText(
  stderr: string,
  normalize: (v: unknown, key?: string) => unknown,
): unknown {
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

// --- scenarios ---------------------------------------------------------------

interface Scenario {
  name: string;
  steps: Step[];
}

// Wrapped command for `run` success steps: child env carries resolved
// values; stdout/stderr are inherited by contract, so the marker file is
// the only comparable evidence. `{out}` is per-side.
const RUN_SH_ARGV = [
  "sh",
  "-c",
  // biome-ignore lint/suspicious/noTemplateCurlyInString: literal shell expansion, not a template
  'echo "ALPHA=[$ALPHA_KEY] BETA=[$BETA_KEY] NOPE=[${NOPE_VAR:-unset}]" > "$1"',
  "_",
  "{out}",
];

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
      { rs: ["resolve"] },
      { rs: ["resolve", "--binding"] },
      { rs: ["resolve", "--binding", "nope"] },
      { rs: ["resolve", "--binding", "bad-env"] },
      { rs: ["resolve", "--binding", "bad-ref"] },
      { rs: ["resolve", "--binding", "dup-a", "--binding", "dup-b"] },
      { rs: ["run"] },
      { rs: ["run", "--binding", "alpha"] },
      { rs: ["run", "--binding", "alpha", "--"] },
      { rs: ["inject"] },
      { rs: ["inject", "--binding", "alpha"] },
      { rs: ["inject", "--binding", "alpha", "--surface", "bogus"] },
      { rs: ["inject", "--binding", "alpha", "--surface", "pane", "--direction", "sideways"] },
      { rs: ["config", "--bogus-flag"] },
      { rs: ["list"] },
    ],
  },
  {
    name: "capability-config",
    steps: [
      { rs: ["capability"] },
      { rs: ["capability", "--probe"] },
      { rs: ["capability", "--infisical-bin", stubPath] },
      { rs: ["capability", "--probe", "--infisical-bin", "/nonexistent/infisical-xyz"] },
      { rs: ["config"] },
      // Alternate config fixtures via env override.
      {
        rs: ["config"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:nodomain}" },
      },
      {
        rs: ["capability"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:nodomain}" },
      },
      {
        rs: ["config"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:badjson}" },
      },
      {
        rs: ["resolve", "--binding", "alpha"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:badjson}" },
      },
      // Missing config file entirely → empty config.
      {
        rs: ["config"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:missing}" },
      },
    ],
  },
  {
    name: "config-init",
    steps: [
      {
        rs: ["config", "--init"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:init}" },
      },
      // Second init refuses to overwrite.
      {
        rs: ["config", "--init"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:init}" },
      },
      {
        rs: ["config"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:init}" },
      },
    ],
  },
  {
    name: "resolve-matrix",
    steps: [
      { rs: ["resolve", "--binding", "alpha"] },
      { rs: ["resolve", "--binding", "alpha", "--binding", "beta"] },
      // Partial: missing → unresolved, unreachable → provider_unreachable,
      // noauth → auth_missing, broken → provider_error.
      {
        rs: ["resolve", "--binding", "alpha", "--binding", "missing"],
      },
      { rs: ["resolve", "--binding", "unreachable"] },
      { rs: ["resolve", "--binding", "noauth"] },
      { rs: ["resolve", "--binding", "broken"] },
      // Mixed statuses in one call.
      {
        rs: ["resolve", "--binding", "alpha", "--binding", "missing", "--binding", "noauth"],
      },
      // No projectId anywhere → config_error per binding.
      {
        rs: ["resolve", "--binding", "solo"],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:noproj}" },
      },
      // --timeout plumbing (stub is instant; value is accepted).
      { rs: ["resolve", "--binding", "alpha", "--timeout", "5000"] },
      { rs: ["resolve", "--binding", "alpha", "--timeout", "abc"] },
      // Duplicate --binding name → env already resolved.
      { rs: ["resolve", "--binding", "alpha", "--binding", "alpha"] },
      // -b alias.
      { rs: ["resolve", "-b", "alpha"] },
    ],
  },
  {
    name: "run",
    steps: [
      // Success: wrapped command writes marker file; child env carries
      // resolved values (compared via file, never via captured stdio).
      {
        rs: ["run", "--binding", "alpha", "--", ...RUN_SH_ARGV],
      },
      // Multiple bindings.
      {
        rs: ["run", "--binding", "alpha", "--binding", "beta", "--", ...RUN_SH_ARGV],
      },
      // Resolution failure → command not started, JSON on stderr.
      {
        rs: ["run", "--binding", "missing", "--", "echo", "never-runs"],
      },
      // Unknown binding.
      {
        rs: ["run", "--binding", "nope", "--", "echo", "never-runs"],
      },
      // Spawn failure → spawn_failed envelope.
      {
        rs: ["run", "--binding", "alpha", "--", "/nonexistent/bin/secrets-diff-xyz"],
      },
      // Child exit code propagates.
      {
        rs: ["run", "--binding", "alpha", "--", "sh", "-c", "exit 42"],
      },
    ],
  },
  {
    name: "inject",
    steps: [
      // workspace / tab / pane surfaces against the fake socket.
      { rs: ["inject", "--binding", "alpha", "--surface", "workspace"] },
      { rs: ["inject", "--binding", "alpha", "--binding", "beta", "--surface", "tab"] },
      { rs: ["inject", "--binding", "alpha", "--surface", "pane"] },
      {
        rs: ["inject", "--binding", "alpha", "--surface", "pane", "--direction", "down"],
      },
      {
        rs: ["inject", "--binding", "alpha", "--surface", "pane", "--target-pane", "w1:p1"],
      },
      {
        rs: ["inject", "--binding", "alpha", "--surface", "tab", "--workspace", "w9"],
      },
      {
        rs: [
          "inject",
          "--binding",
          "alpha",
          "--surface",
          "workspace",
          "--cwd",
          "/tmp/x",
          "--label",
          "L",
          "--focus",
          "--ratio",
          "0.5",
        ],
      },
      // Resolution failure → surface not created (no socket call).
      {
        rs: ["inject", "--binding", "missing", "--surface", "workspace"],
      },
      // Unreachable socket → transport error kind.
      {
        rs: ["inject", "--binding", "alpha", "--surface", "workspace"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      // --socket consistent / --session derived / conflict.
      {
        rs: ["inject", "--binding", "alpha", "--surface", "workspace", "--socket", "{sock}"],
      },
      {
        rs: ["inject", "--binding", "alpha", "--surface", "workspace", "--session", "agents"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      {
        rs: [
          "inject",
          "--binding",
          "alpha",
          "--surface",
          "workspace",
          "--socket",
          "{sock}",
          "--session",
          "agents",
        ],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      // panes.ts socketFor: explicit --socket wins VERBATIM — ambient
      // HERDR_SOCKET_PATH is ignored entirely (no conflict check).
      {
        rs: ["inject", "--binding", "alpha", "--surface", "workspace", "--socket", "{sock}"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      // --session alone still consistency-checks ambient env.
      {
        rs: ["inject", "--binding", "alpha", "--surface", "workspace", "--session", "agents"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    ],
  },
  {
    name: "tui-non-tty",
    // Piped/closed stdin → honest plain-text binding list (no fake TUI).
    steps: [
      { rs: ["tui"], tsScript: "tui", ts: [] },
      { rs: ["tui", "bogus"], tsScript: "tui", ts: ["bogus"] },
      { rs: ["tui", "--help"], tsScript: "tui", ts: ["--help"] },
      {
        rs: ["tui"],
        tsScript: "tui",
        ts: [],
        env: { HERDR_PLUGIN_CONFIG_DIR: "{cfg:nodomain}" },
      },
      // `open` action helper → plugin.pane.open (ambient socket, mutation).
      { rs: ["tui", "open"], tsScript: "tui", ts: ["open"] },
      {
        rs: ["tui", "open"],
        tsScript: "tui",
        ts: ["open"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      // No ambient target → mutation:true fails closed (target_required).
      {
        rs: ["tui", "open"],
        tsScript: "tui",
        ts: ["open"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
    ],
  },
];

// --- runner -----------------------------------------------------------------

const tsState = freshDirs("ts");
const rsState = freshDirs("rs");
const tsXdg = mkdtempSync("/tmp/ads-ts-");
const rsXdg = mkdtempSync("/tmp/ads-rs-");
const tsFake = await makeFakeHerdr(path.join(work, "fake-ts"), tsXdg);
const rsFake = await makeFakeHerdr(path.join(work, "fake-rs"), rsXdg);
const fakes = [tsFake, rsFake];
const missingSock = path.join(work, "no-such-herdr.sock");
// Per-side `run` marker files (child stdio is inherited → file is the
// only comparable evidence that resolved env reached the child).
const tsOut = path.join(work, "ts-run-out.txt");
const rsOut = path.join(work, "rs-run-out.txt");
// Per-side init target for config --init that must NOT collide with the
// shared {cfg:init} fixture (each side gets its own empty dir).
mkdirSync(cfgPath(tsState, "init"), { recursive: true });
mkdirSync(cfgPath(rsState, "init"), { recursive: true });
scrubPathsInit(tsState, rsState, fakes);

const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();

function cfgPath(dirs: SideDirs, name: string): string {
  const p = dirs.configs.get(name);
  if (!p) throw new Error(`unknown config fixture: ${name}`);
  return p;
}

function sideEnv(dirs: SideDirs, fake: FakeHerdr): Record<string, string> {
  const env = testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    XDG_CONFIG_HOME: fake.xdgHome,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
    HERDR_PLUGIN_CONFIG_DIR: cfgPath(dirs, "main"),
  });
  // Stub infisical first on PATH (both sides share the read-only stub).
  env.PATH = `${stubBinDir}${path.delimiter}${env.PATH ?? ""}`;
  return env;
}

function applyStepEnv(
  base: Record<string, string>,
  step: Step,
  fake: FakeHerdr,
  dirs: SideDirs,
  outFile: string,
): Record<string, string> {
  const env = { ...base };
  for (const key of step.envUnset ?? []) delete env[key];
  if (step.env) {
    for (const [k, v] of Object.entries(step.env)) {
      env[k] = v
        .replaceAll("{sock}", fake.socketPath)
        .replaceAll("{missingSock}", missingSock)
        .replace(/\{cfg:(\w+)\}/g, (_, name) => cfgPath(dirs, name))
        .replaceAll("{out}", outFile);
    }
  }
  return env;
}

/** Replace `{sock}`/`{missingSock}`/`{cfg:*}`/`{out}` placeholders per side. */
function resolveArgs(argv: string[], fake: FakeHerdr, dirs: SideDirs, outFile: string): string[] {
  return argv.map((a) =>
    a
      .replaceAll("{sock}", fake.socketPath)
      .replaceAll("{missingSock}", missingSock)
      .replace(/\{cfg:(\w+)\}/g, (_, name) => cfgPath(dirs, name))
      .replaceAll("{out}", outFile),
  );
}

function readOut(file: string): string {
  try {
    return readFileSync(file, "utf8");
  } catch {
    return "";
  }
}

let failures = 0;
let comparisons = 0;

async function runScenario(sc: Scenario): Promise<void> {
  for (const [i, step] of sc.steps.entries()) {
    const tsStep: Step = {
      ...step,
      rs: resolveArgs(step.rs, tsFake, tsState, tsOut),
      ts: step.ts ? resolveArgs(step.ts, tsFake, tsState, tsOut) : undefined,
    };
    const rsStep: Step = {
      ...step,
      rs: resolveArgs(step.rs, rsFake, rsState, rsOut),
      ts: step.ts ? resolveArgs(step.ts, rsFake, rsState, rsOut) : undefined,
    };
    const tsCallsBefore = tsFake.calls.length;
    const rsCallsBefore = rsFake.calls.length;
    rmSync(tsOut, { force: true });
    rmSync(rsOut, { force: true });
    const [ts, rs] = await Promise.all([
      runTs(tsStep, applyStepEnv(sideEnv(tsState, tsFake), tsStep, tsFake, tsState, tsOut)),
      runRust(rsStep, applyStepEnv(sideEnv(rsState, rsFake), rsStep, rsFake, rsState, rsOut)),
    ]);

    comparisons += 1;
    const label = `${sc.name}#${i + 1} ${step.rs.join(" ")}`;
    const tsNormDoc = {
      status: ts.status,
      stdout: tsNorm.normalizeStdout(ts.stdout),
      stderr: tsNorm.normalizeStderr(ts.stderr),
      run_out: scrubString(readOut(tsOut)),
      calls: tsNorm.normalizeCalls(tsFake.calls.slice(tsCallsBefore)),
    };
    const rsNormDoc = {
      status: rs.status,
      stdout: rsNorm.normalizeStdout(rs.stdout),
      stderr: rsNorm.normalizeStderr(rs.stderr),
      run_out: scrubString(readOut(rsOut)),
      calls: rsNorm.normalizeCalls(rsFake.calls.slice(rsCallsBefore)),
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
}

try {
  for (const sc of SCENARIOS) {
    await runScenario(sc);
  }
} finally {
  await Promise.all(fakes.map((f) => f.close()));
  rmSync(tsXdg, { recursive: true, force: true });
  rmSync(rsXdg, { recursive: true, force: true });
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
