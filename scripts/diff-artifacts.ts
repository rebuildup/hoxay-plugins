/**
 * TS↔Rust output-parity diff harness for rebuildup.artifacts (Issue #325).
 *
 * Modeled on scripts/diff-machines.ts (#326) / diff-controls.ts (#324).
 * The TypeScript implementation is reconstructed on the fly: `git archive`
 * extracts `plugins/artifacts` + `packages` at the pinned pre-removal
 * commit into a temp dir, then runs BOTH
 * `bun <tmp>/plugins/artifacts/src/cli.ts` (or `src/tui.ts` for the
 * non-TTY fallback step) and the shipped `plugins/artifacts/bin/artifacts`
 * against IDENTICAL fake herdr sockets — one per side, same snapshot and
 * same call log — with per-side isolated HERDR_PLUGIN_STATE_DIR/CONFIG_DIR
 * and XDG_CONFIG_HOME (so `--session`/`HERDR_SESSION` derived socket paths
 * resolve inside the temp tree, never the developer's real herdr config).
 *
 * The fake herdr socket is an in-process newline-JSON server (same wire
 * protocol as tests/helpers/fake-herdr.ts on the controls branch): it
 * answers `session.snapshot` with a fixed session/panes/agents fixture and
 * records `agent.prompt` / `pane.send_text` calls for comparison.
 *
 * Every command's stdout AND stderr (exit code included) is compared
 * after:
 *   - sorting object keys recursively (JSON key order is not contract),
 *   - normalizing volatile fields (generated_at/created_at ISO dates),
 *   - canonicalizing random artifact ids (`art-<24 hex>` → per-side
 *     `art-canon-<n>` assigned in first-seen order — both sides register
 *     the same sequence, so canonical ids align),
 *   - re-sorting `results`/`entries` arrays by canonical artifact_id
 *     (verify/gc order by the random id itself — meaningless across
 *     implementations; list/search/export `artifacts` order by
 *     created_at IS contract and is preserved),
 *   - scrubbing tmp paths (state/config dirs, socket dirs, extracted TS
 *     root, fixture dir, the Rust binary path),
 *   - normalizing runtime-specific transport-error text.
 *
 * Documented intentional divergences (normalized on both sides):
 *   - `usage`/hint strings name the invocation: TS prints
 *     `bun run src/cli.ts …`, the native binary prints `artifacts …`.
 *   - Transport error text: node `connect ENOENT` vs Rust `io: …`.
 *
 * Usage:
 *   bun scripts/diff-artifacts.ts [--ts-commit <sha>] [--keep]
 *
 * Defaults: --ts-commit = parent of the commit that deleted
 * plugins/artifacts/src/cli.ts, falling back to HEAD while the TS
 * implementation still exists. Exits non-zero on any diff.
 * Documented in docs/research/artifacts-native-rust.md.
 */

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { artifactsBinary } from "../tests/helpers/artifacts-bin";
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

// The commit that deleted plugins/artifacts/src/cli.ts; its parent still
// has the full TS implementation. While the TS tree is still present
// (pre-removal), no deletion commit exists — fall back to HEAD.
const deletionCommit = git(
  "log",
  "--diff-filter=D",
  "--format=%H",
  "-1",
  "--",
  "plugins/artifacts/src/cli.ts",
);
const tsCommit =
  argValue("--ts-commit") ??
  (deletionCommit === "" ? git("rev-parse", "HEAD") : git("rev-parse", `${deletionCommit}~1`));

// --- extract TS snapshot --------------------------------------------------

const work = mkdtempSync(path.join(tmpdir(), "artifacts-diff-"));
const tsRoot = path.join(work, "ts");
mkdirSync(tsRoot, { recursive: true });
{
  // plugins/artifacts (TS sources) + packages/* (shared TS deps it
  // imports: herdr-client socket/target, tui components).
  const archive = spawnSync("git", ["archive", tsCommit, "plugins/artifacts", "packages"], {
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
const tsCli = path.join(tsRoot, "plugins/artifacts/src/cli.ts");
const tsTui = path.join(tsRoot, "plugins/artifacts/src/tui.ts");
const rustBin = artifactsBinary();

// --- fixture payloads ------------------------------------------------------

const fixturesDir = path.join(work, "fixtures");
mkdirSync(fixturesDir, { recursive: true });
writeFileSync(
  path.join(fixturesDir, "report.html"),
  "<!doctype html>\n<html><body><h1>Diff Report</h1><p>parity fixture</p></body></html>\n",
);
writeFileSync(
  path.join(fixturesDir, "pixel.png"),
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]),
);
writeFileSync(path.join(fixturesDir, "paper.pdf"), "%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF\n");
writeFileSync(path.join(fixturesDir, "notes.txt"), "plain text fixture\nwith two lines\n");
writeFileSync(path.join(fixturesDir, "blob.bin"), Buffer.from([0, 1, 2, 3, 250, 251, 252]));
writeFileSync(path.join(fixturesDir, "empty.bin"), "");

// --- fake herdr sockets -----------------------------------------------------
//
// One server triple per side (main socket + derived default/named-session
// sockets under that side's XDG_CONFIG_HOME). All listeners share the
// side's call log so `agent.prompt`/`pane.send_text` wire calls compare.

interface FakeCall {
  method: string;
  params: unknown;
}

const SNAPSHOT = {
  session: { name: "test-session" },
  panes: [
    { pane_id: "w1:p1", workspace_id: "w1", tab_id: "w1:t1", cwd: "/tmp", focused: true },
    { pane_id: "w1:p2", workspace_id: "w1", tab_id: "w1:t1" },
    { pane_id: "w2:p9", workspace_id: "w2", tab_id: "w2:t1" },
  ],
  agents: {
    "w1:p1": { agent_session: { value: "sess-agent-1" } },
    "w2:p9": { agent_session: { value: "sess-agent-9" } },
  },
};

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
  // Derived session sockets live under $XDG_CONFIG_HOME/herdr — keep the
  // xdg home on a short /tmp path so the unix socket path stays under the
  // platform SUN_LEN limit (deep mkdtemp paths overflow it).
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
        if (message.method === "session.snapshot") {
          conn.write(`${JSON.stringify({ id: message.id, result: { snapshot: SNAPSHOT } })}\n`);
        } else if (message.method === "agent.prompt" || message.method === "pane.send_text") {
          calls.push({ method: message.method, params: message.params });
          conn.write(`${JSON.stringify({ id: message.id, result: {} })}\n`);
        } else {
          conn.write(`${JSON.stringify({ id: message.id, result: {} })}\n`);
        }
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
              // Also drop idle keep-alive connections so close() completes.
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

interface Dirs {
  stateDir: string;
  configDir: string;
  xdgDir: string;
}
function freshDirs(tag: string): Dirs {
  const dir = mkdtempSync(path.join(tmpdir(), `artifacts-diff-${tag}-`));
  return {
    stateDir: path.join(dir, "state"),
    configDir: path.join(dir, "config"),
    xdgDir: path.join(dir, "xdg"),
  };
}

// --- normalization ----------------------------------------------------------

const VOLATILE_KEYS = new Set(["generated_at"]);
const ISO_TS = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/;
// Random artifact ids: `art-<24 lowercase hex>` on both sides with
// independent RNG. Canonicalize per side in first-seen order; both sides
// execute the same register sequence so `art-canon-1` aligns.
const ART_ID = /art-[0-9a-f]{24}/g;

let scrubPaths: string[] = [];
function scrubPathsInit(tsDirs: Dirs, rsDirs: Dirs, fakes: FakeHerdr[]) {
  const candidates = [
    fixturesDir,
    tsDirs.stateDir,
    tsDirs.configDir,
    tsDirs.xdgDir,
    rsDirs.stateDir,
    rsDirs.configDir,
    rsDirs.xdgDir,
    ...fakes.flatMap((f) => [path.dirname(f.socketPath), f.xdgHome, path.join(f.xdgHome, "herdr")]),
    rustBin,
    safeRealpath(rustBin),
    tsRoot,
    safeRealpath(tsRoot),
    tsCli,
    tsTui,
  ];
  scrubPaths = [...new Set(candidates.filter(Boolean))].sort((a, b) => b.length - a.length);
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
  for (const p of scrubPaths) {
    if (p && out.includes(p)) out = out.split(p).join("<tmp>");
  }
  return (
    out
      // Usage/help/fallback strings name the CLI invocation: TS prints
      // `bun run src/cli.ts …` / `bun <tmp>/…/src/cli.ts …`, the shipped
      // binary prints `artifacts …`.
      .split("bun run src/cli.ts")
      .join("artifacts")
      .split("bun run src/tui.ts")
      .join("artifacts tui")
      .split("bun <tmp>/plugins/artifacts/src/cli.ts")
      .join("artifacts")
      .split("bun <tmp>/plugins/artifacts/src/tui.ts")
      .join("artifacts tui")
      // Transport-error text is runtime-specific, not contract: node
      // reports `connect ENOENT <path>`, Rust reports
      // `io: No such file or directory (os error 2)`. The structured
      // `kind: session_unreachable` is what callers branch on.
      .replace(/connect ENOENT \S+/g, "connect <err>")
      .replace(/connect EINVAL \S+/g, "connect <err>")
      .replace(/ENOENT: no such file or directory, connect \S+/g, "connect <err>")
      .replace(/io: No such file or directory \(os error 2\)/g, "connect <err>")
      .replace(/No such file or directory \(os error 2\)/g, "connect <err>")
      // Derived named-session socket paths can exceed the platform
      // unix-socket limit in deep tmp dirs; both sides fail to connect,
      // with runtime-specific wording.
      .replace(/path must be shorter than SUN_LEN/g, "connect <err>")
      // `session_unreachable` message wording is runtime-specific; the
      // structured kind/code fields are the contract.
      .replace(/herdr session unreachable:[^\n"\\]*/g, "herdr session unreachable: connect <err>")
  );
}

/** Per-side normalizer: canonical artifact ids + JSON normalization. */
// Embedded ISO-8601 timestamps (plain-text TUI fallback output) — the
// anchored ISO_TS check only catches whole-string values.
const ISO_TS_EMBEDDED = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g;

function makeNormalizer() {
  const idMap = new Map<string, string>();
  let counter = 0;
  function canonIds(s: string): string {
    return s.replace(ART_ID, (m) => {
      let c = idMap.get(m);
      if (c === undefined) {
        counter += 1;
        c = `art-canon-${counter}`;
        idMap.set(m, c);
      }
      return c;
    });
  }
  function normalize(value: unknown, key?: string): unknown {
    if (typeof value === "string") {
      if (key !== undefined && VOLATILE_KEYS.has(key)) return "<volatile>";
      if (ISO_TS.test(value)) return "<volatile>";
      return scrubString(canonIds(value)).replace(ISO_TS_EMBEDDED, "<volatile>");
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
  // verify `results` / gc `entries` are sorted by the random artifact_id
  // upstream — an order that cannot survive independent RNG. Re-sort by
  // the canonical id (equivalent to sorting by artifact_id once ids are
  // canonical). `artifacts` arrays keep created_at order (contract).
  function resortIdOrdered(node: unknown): unknown {
    if (Array.isArray(node)) {
      return node.map(resortIdOrdered);
    }
    if (node !== null && typeof node === "object") {
      const src = node as Record<string, unknown>;
      const out: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(src)) {
        const nv = resortIdOrdered(v);
        if (
          (k === "results" || k === "entries") &&
          Array.isArray(nv) &&
          nv.every(
            (e) =>
              e !== null &&
              typeof e === "object" &&
              typeof (e as Record<string, unknown>).artifact_id === "string",
          )
        ) {
          out[k] = [...nv].sort((a, b) => {
            const ai = String((a as Record<string, unknown>).artifact_id);
            const bi = String((b as Record<string, unknown>).artifact_id);
            return ai === bi
              ? JSON.stringify(a).localeCompare(JSON.stringify(b))
              : ai.localeCompare(bi);
          });
        } else {
          out[k] = nv;
        }
      }
      return out;
    }
    return node;
  }
  return {
    normalizeStdout: (stdout: string): unknown =>
      resortIdOrdered(normalize(parseJsonOrText(stdout))),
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

// stderr carries either nothing (success) or a single-line JSON error
// envelope `{contract, ok:false, error:{...}}`; fall back to per-line
// normalization for anything else.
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

const F = (name: string) => path.join(fixturesDir, name);

const SCENARIOS: Scenario[] = [
  {
    name: "usage-errors",
    steps: [
      { rs: ["bogus"] },
      { rs: ["capability", "extra"] },
      { rs: ["help", "extra"] },
      { rs: ["list", "--bogus"] },
      { rs: ["list", "extra"] },
      { rs: ["register"] },
      { rs: ["register", "--path"] },
      { rs: ["register", "--path", F("notes.txt"), "--stdin"] },
      { rs: ["register", "--path", F("notes.txt"), "--path", F("blob.bin")] },
      { rs: ["register", "--path", F("notes.txt"), "--kind", "bogus"] },
      { rs: ["register", "--path", F("notes.txt"), "--storage", "bogus"] },
      { rs: ["register", "--path", F("notes.txt"), "--created-by", "bogus"] },
      { rs: ["get"] },
      { rs: ["get", "a", "b"] },
      { rs: ["search"] },
      { rs: ["verify", "a", "b"] },
      { rs: ["delete"] },
      { rs: ["deliver"] },
      { rs: ["deliver", "art-x", "--agent"] },
      { rs: ["gc"] },
      { rs: ["gc", "--older-than"] },
      { rs: ["export", "extra"] },
      { rs: ["list", "--limit", "abc"] },
      { rs: ["list", "--limit", "-1"] },
      { rs: ["list", "--since", "not-a-date"] },
    ],
  },
  {
    name: "capability-help",
    steps: [{ rs: ["capability"] }, { rs: ["help"] }, { rs: ["--help"] }, { rs: ["-h"] }],
  },
  {
    name: "register-matrix",
    steps: [
      {
        rs: [
          "register",
          "--path",
          F("report.html"),
          "--title",
          "Diff Report",
          "--ref",
          "art-seed-1",
          "--ref",
          "art-seed-2",
        ],
      },
      { rs: ["register", "--path", F("pixel.png"), "--kind", "image", "--storage", "path_ref"] },
      { rs: ["register", "--path", F("paper.pdf")] },
      { rs: ["register", "--path", F("notes.txt")] },
      { rs: ["register", "--path", F("blob.bin"), "--kind", "other"] },
      {
        rs: ["register", "--stdin", "--kind", "html", "--title", "Stdin Doc"],
        stdinData: "<h1>stdin html</h1>\n",
      },
      { rs: ["register", "--path", F("empty.bin")] },
      // --pane resolves owner.agent_session via session.snapshot.
      { rs: ["register", "--path", F("notes.txt"), "--pane", "w1:p1", "--created-by", "agent"] },
      // --pane on a pane with no agent → agent_session stays absent.
      { rs: ["register", "--path", F("notes.txt"), "--pane", "w1:p2"] },
      // Source errors.
      { rs: ["register", "--path", F("missing.bin")] },
      { rs: ["register", "--path", fixturesDir] },
      // kind validation refusals/warnings.
      { rs: ["register", "--path", F("notes.txt"), "--kind", "html"] },
      { rs: ["register", "--path", F("pixel.png"), "--kind", "pdf"] },
    ],
  },
  {
    name: "list-get-search-verify",
    steps: [
      { rs: ["list"] },
      { rs: ["list", "--limit", "0"] },
      { rs: ["list", "--limit", "2"] },
      { rs: ["list", "--kind", "html"] },
      { rs: ["list", "--kind", "image"] },
      { rs: ["list", "--pane", "w1:p1"] },
      { rs: ["list", "--agent", "sess-agent-1"] },
      { rs: ["list", "--created-by", "agent"] },
      { rs: ["list", "--session", "test-session"] },
      { rs: ["list", "--since", "2000-01-01T00:00:00Z"] },
      { rs: ["list", "--until", "2000-01-01T00:00:00Z"] },
      { rs: ["get", "{aid}"] },
      { rs: ["get", "art-0000000000000000000000ff"] },
      { rs: ["search", "Report"] },
      { rs: ["search", "stdin"] },
      { rs: ["search", "--kind", "file", "notes"] },
      { rs: ["search", "zzz-no-match-zzz"] },
      { rs: ["verify"] },
      { rs: ["verify", "{aid}"] },
      { rs: ["verify", "art-0000000000000000000000ff"] },
      { rs: ["verify", "art-0000000000000000000000ff", "{aid}"] },
    ],
  },
  {
    name: "export",
    steps: [
      { rs: ["export"] },
      { rs: ["export", "--limit", "2"] },
      { rs: ["export", "--kind", "html"] },
      { rs: ["export", "--agent", "sess-agent-1"] },
      { rs: ["export", "--created-by", "cli"] },
      { rs: ["export", "--session", "test-session"] },
      { rs: ["export", "--since", "2000-01-01T00:00:00Z", "--until", "2999-01-01T00:00:00Z"] },
    ],
  },
  {
    name: "deliver",
    steps: [
      // {aid} = last registered artifact (notes.txt --pane w1:p2).
      { rs: ["deliver", "{aid}", "--agent", "w1:p1"] },
      { rs: ["deliver", "{aid}", "--agent", "w1:p1", "--note", "review this artifact"] },
      { rs: ["deliver", "{aid}", "--pane", "w1:p2"] },
      // Pane exists but hosts no agent → agent_not_found.
      { rs: ["deliver", "{aid}", "--agent", "w1:p2"] },
      // Unknown pane → target_not_found.
      { rs: ["deliver", "{aid}", "--pane", "w9:p9"] },
      { rs: ["deliver", "{aid}", "--agent", "w9:p9"] },
      // Missing artifact → not_found before any send.
      { rs: ["deliver", "art-0000000000000000000000ff", "--pane", "w1:p1"] },
      // Flag/target validation.
      { rs: ["deliver", "{aid}", "--pane", "w1:p1", "--agent", "w1:p1"] },
      { rs: ["deliver", "{aid}", "--pane"] },
      // Referenced artifact (first register carried --ref x2) delivers fine.
      { rs: ["deliver", "{aidFirst}", "--pane", "w1:p2", "--note", "first"] },
    ],
  },
  {
    name: "delete",
    steps: [
      // {aid} = last registered artifact (notes.txt --pane w1:p2, unreferenced).
      { rs: ["delete", "{aid}"] },
      { rs: ["delete", "{aid}"] },
      // Referenced artifact (first register carried --ref x2) refuses
      // without --force, then force-deletes.
      { rs: ["delete", "{aidFirst}"] },
      { rs: ["delete", "{aidFirst}", "--force"] },
      { rs: ["delete", "art-0000000000000000000000ff"] },
      { rs: ["delete", "{aid}", "--bogus"] },
    ],
  },
  {
    name: "gc",
    steps: [
      { rs: ["gc", "--older-than", "not-a-date"] },
      { rs: ["gc", "--older-than", "2999-01-01T00:00:00Z", "--dry-run"] },
      { rs: ["gc", "--older-than", "2000-01-01T00:00:00Z", "--dry-run"] },
      { rs: ["gc", "--older-than", "2000-01-01T00:00:00Z"] },
      { rs: ["gc", "--older-than", "2999-01-01T00:00:00Z", "--dry-run"] },
      // Real collect of everything expired (all fixtures are "old"):
      // referenced artifacts are skipped, the rest are deleted.
      { rs: ["gc", "--older-than", "2999-01-01T00:00:00Z"] },
      { rs: ["gc", "--older-than", "2999-01-01T00:00:00Z", "--dry-run"] },
      { rs: ["gc", "--older-than", "2000-01-01T00:00:00Z", "--dry-run", "--bogus"] },
    ],
  },
  {
    name: "target-flags",
    steps: [
      // Explicit --socket to the same fake socket: consistent, works.
      { rs: ["list", "--socket", "{sock}"] },
      // --session conflicts with ambient HERDR_SOCKET_PATH (fail closed).
      { rs: ["list", "--session", "agents"] },
      // --socket conflicting with a DIFFERENT ambient socket path →
      // target_conflict (fail closed).
      {
        rs: ["list", "--socket", "{sock}"],
        env: { HERDR_SOCKET_PATH: "{sock2}" },
      },
      // Positive --session: drop ambient socket, derived path under
      // per-side XDG_CONFIG_HOME hits the fake named-session socket.
      {
        rs: ["list", "--session", "agents"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      {
        rs: ["register", "--path", F("notes.txt"), "--session", "agents"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      // HERDR_SESSION ambient (no socket env) → derived session socket.
      {
        rs: ["list"],
        envUnset: ["HERDR_SOCKET_PATH"],
        env: { HERDR_SESSION: "agents" },
      },
      // --socket + --session consistent pair (derived == explicit).
      {
        rs: ["list", "--socket", "{sessionSock}", "--session", "agents"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      // --socket + --session inconsistent pair → target_conflict.
      {
        rs: ["list", "--socket", "{sock}", "--session", "agents"],
        envUnset: ["HERDR_SOCKET_PATH"],
      },
      // --timeout plumbing (ignored when absent upstream).
      { rs: ["list", "--timeout", "5000"] },
      { rs: ["list", "--timeout", "abc"] },
    ],
  },
  {
    name: "session-unreachable",
    steps: [
      {
        rs: ["list"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      {
        rs: ["register", "--path", F("notes.txt")],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      {
        rs: ["get", "{aid}"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      {
        rs: ["verify"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      {
        rs: ["deliver", "{aid}", "--pane", "w1:p1"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      // gc is pure plugin-state work — works with no reachable session.
      {
        rs: ["gc", "--older-than", "2999-01-01T00:00:00Z", "--dry-run"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
      // capability/help never touch the socket.
      {
        rs: ["capability"],
        env: { HERDR_SOCKET_PATH: "{missingSock}" },
      },
    ],
  },
  {
    name: "tui-non-tty",
    // Piped/closed stdin → honest plain-text list (no fake TUI).
    steps: [
      { rs: ["tui"], tsScript: "tui", ts: [] },
      { rs: ["tui", "bogus"], tsScript: "tui", ts: ["bogus"] },
      { rs: ["tui", "--help"], tsScript: "tui", ts: ["--help"] },
    ],
  },
];

// --- runner -----------------------------------------------------------------

const tsState = freshDirs("ts");
const rsState = freshDirs("rs");
// Short XDG homes keep derived session socket paths under SUN_LEN.
const tsXdg = mkdtempSync("/tmp/adx-ts-");
const rsXdg = mkdtempSync("/tmp/adx-rs-");
const tsFake = await makeFakeHerdr(path.join(work, "fake-ts"), tsXdg);
const rsFake = await makeFakeHerdr(path.join(work, "fake-rs"), rsXdg);
const fakes = [tsFake, rsFake];
const missingSock = path.join(work, "no-such-herdr.sock");
scrubPathsInit(tsState, rsState, fakes);

const tsNorm = makeNormalizer();
const rsNorm = makeNormalizer();

function sideEnv(dirs: Dirs, fake: FakeHerdr): Record<string, string> {
  return testEnv({
    HERDR_SOCKET_PATH: fake.socketPath,
    XDG_CONFIG_HOME: fake.xdgHome,
    HERDR_PLUGIN_STATE_DIR: dirs.stateDir,
    HERDR_PLUGIN_CONFIG_DIR: dirs.configDir,
  });
}

function applyStepEnv(
  base: Record<string, string>,
  step: Step,
  fake: FakeHerdr,
): Record<string, string> {
  const env = { ...base };
  for (const key of step.envUnset ?? []) delete env[key];
  if (step.env) {
    for (const [k, v] of Object.entries(step.env)) {
      env[k] = v
        .replaceAll("{sock}", fake.socketPath)
        .replaceAll("{sock2}", path.join(work, "other-herdr.sock"))
        .replaceAll("{sessionSock}", fake.sessionSocket)
        .replaceAll("{missingSock}", missingSock);
    }
  }
  return env;
}

/** Replace `{aid}`/`{aidFirst}`/`{sock}` placeholders per side. */
function resolveArgs(argv: string[], fake: FakeHerdr, ids: string[]): string[] {
  const first = ids.at(-1) ?? "art-0000000000000000000000ff";
  const recent = ids[0] ?? first;
  return argv.map((a) =>
    a
      .replaceAll("{aidFirst}", first)
      .replaceAll("{aid}", recent)
      .replaceAll("{sock}", fake.socketPath)
      .replaceAll("{sock2}", path.join(work, "other-herdr.sock"))
      .replaceAll("{sessionSock}", fake.sessionSocket)
      .replaceAll("{missingSock}", missingSock),
  );
}

/**
 * Collect artifact_ids ONLY from `register` outputs — list/search/verify
 * order by created_at or the random id itself, so "most recent" is only
 * meaningful for the register command's own `artifact` payload.
 */
function idsFromStdout(stdout: string): string[] {
  const ids: string[] = [];
  try {
    const doc = JSON.parse(stdout) as Record<string, unknown>;
    if (doc.command !== "register") return ids;
    const artifact = doc.artifact as Record<string, unknown> | undefined;
    if (artifact && typeof artifact.artifact_id === "string") {
      ids.push(artifact.artifact_id);
    }
  } catch {
    /* non-JSON */
  }
  return ids;
}

let failures = 0;
let comparisons = 0;
// Per-side artifact id history: ids[0] = most recent register output,
// ids[1] = the one before it (used by the delete scenario's {aid2}).
const tsIds: string[] = [];
const rsIds: string[] = [];

async function runScenario(sc: Scenario): Promise<void> {
  // Per-scenario id stacks: {aid} should refer to artifacts registered
  // *within* the scenario where possible; fall back to global history.
  const tsLocal: string[] = [];
  const rsLocal: string[] = [];
  for (const [i, step] of sc.steps.entries()) {
    const tsStep: Step = {
      ...step,
      rs: resolveArgs(step.rs, tsFake, [...tsLocal, ...tsIds]),
      ts: step.ts ? resolveArgs(step.ts, tsFake, [...tsLocal, ...tsIds]) : undefined,
    };
    const rsStep: Step = {
      ...step,
      rs: resolveArgs(step.rs, rsFake, [...rsLocal, ...rsIds]),
      ts: step.ts ? resolveArgs(step.ts, rsFake, [...rsLocal, ...rsIds]) : undefined,
    };
    const tsCallsBefore = tsFake.calls.length;
    const rsCallsBefore = rsFake.calls.length;
    const [ts, rs] = await Promise.all([
      runTs(tsStep, applyStepEnv(sideEnv(tsState, tsFake), tsStep, tsFake)),
      runRust(rsStep, applyStepEnv(sideEnv(rsState, rsFake), rsStep, rsFake)),
    ]);
    const tsNewIds = idsFromStdout(ts.stdout);
    const rsNewIds = idsFromStdout(rs.stdout);
    if (tsNewIds.length > 0) tsLocal.unshift(...tsNewIds);
    if (rsNewIds.length > 0) rsLocal.unshift(...rsNewIds);
    tsLocal.splice(8);
    rsLocal.splice(8);
    // Global history mirrors the local stack for cross-scenario refs.
    tsIds.unshift(...tsNewIds);
    rsIds.unshift(...rsNewIds);
    tsIds.splice(16);
    rsIds.splice(16);

    comparisons += 1;
    const label = `${sc.name}#${i + 1} ${step.rs.join(" ")}`;
    const tsNormDoc = {
      status: ts.status,
      stdout: tsNorm.normalizeStdout(ts.stdout),
      stderr: tsNorm.normalizeStderr(ts.stderr),
      calls: tsNorm.normalizeCalls(tsFake.calls.slice(tsCallsBefore)),
    };
    const rsNormDoc = {
      status: rs.status,
      stdout: rsNorm.normalizeStdout(rs.stdout),
      stderr: rsNorm.normalizeStderr(rs.stderr),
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
