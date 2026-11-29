/**
 * Sibling-plugin CLI access for rebuildup.projects (ADR-0029 §2,
 * ADR-0013 env-pin pattern — same shape as plugins/textgen).
 *
 * The repo↔worktree association surface consumes `rebuildup.git`'s
 * public read-only CLI contract (`herdr-plugins.git/v1`) for
 * pane-addressed `status` summaries. The plugin root resolves from:
 *   1. `HERDR_PROJECTS_ROOT_GIT` env override (tests/managed installs),
 *   2. the sibling `plugins/git` directory (repo + managed layout),
 *   3. `herdr plugin list --json` discovery.
 *
 * The child env strips EVERY ambient `HERDR_*` variable (issue #199:
 * an inherited `HERDR_SOCKET_PATH`/`HERDR_SESSION`/plugin-context value
 * would silently redirect the child's socket or state resolution) and
 * then pins only what the git plugin needs: its own state/config dirs,
 * its plugin id, and the resolved socket via `--socket` +
 * `HERDR_SOCKET_PATH`. Other plugins' state files are never read.
 */

import { spawn } from "node:child_process";
import path from "node:path";
import {
  discoverViaHerdr,
  herdrConfigDir,
  herdrStateDir,
  isPluginRoot,
  pluginCliPath,
  pluginDirName,
  pluginPathComponent,
} from "../../../packages/herdr-client/src/index";

export const GIT_PLUGIN_ID = "rebuildup.git";
export const GIT_CONTRACT = "herdr-plugins.git/v1";

/** Env override for tests/managed installs: `HERDR_PROJECTS_ROOT_GIT`. */
const GIT_ROOT_ENV = "HERDR_PROJECTS_ROOT_GIT";

/** This plugin's own root (plugins/projects). */
function projectsPluginRoot(): string {
  const envRoot = process.env.HERDR_PLUGIN_ROOT;
  if (envRoot !== undefined && envRoot !== "") return envRoot;
  // src/plugincli.ts → plugins/projects
  return path.resolve(import.meta.dir, "..");
}

// Native layout (ADR-0035, #292) and legacy TS layout both mark a usable
// plugin root; the manifest is mandatory for this consumer.
const ROOT_CHECK = { requireManifest: true } as const;

async function isGitPluginRoot(dir: string): Promise<boolean> {
  return isPluginRoot(dir, GIT_PLUGIN_ID, ROOT_CHECK);
}

export type GitPluginRootResolution =
  | { ok: true; root: string; via: "override" | "sibling" | "herdr-plugin-list" }
  | { ok: false; error: string };

/**
 * Resolve the rebuildup.git plugin root. Never throws — failures are
 * structured so the association surface can degrade honestly.
 */
export async function resolveGitPluginRoot(): Promise<GitPluginRootResolution> {
  const override = process.env[GIT_ROOT_ENV];
  if (override !== undefined && override !== "") {
    const candidate = path.resolve(override);
    if (await isGitPluginRoot(candidate)) {
      return { ok: true, root: candidate, via: "override" };
    }
    return {
      ok: false,
      error: `${GIT_ROOT_ENV}=${candidate} is not a ${GIT_PLUGIN_ID} plugin`,
    };
  }
  const sibling = path.resolve(projectsPluginRoot(), "..", pluginDirName(GIT_PLUGIN_ID));
  if (await isGitPluginRoot(sibling)) {
    return { ok: true, root: sibling, via: "sibling" };
  }
  const discovered = await discoverViaHerdr(GIT_PLUGIN_ID);
  if (discovered !== null && (await isGitPluginRoot(discovered))) {
    return { ok: true, root: discovered, via: "herdr-plugin-list" };
  }
  return {
    ok: false,
    error:
      `${GIT_PLUGIN_ID} plugin not found; install it or set ${GIT_ROOT_ENV} ` +
      "(resolution: override → sibling → herdr plugin list)",
  };
}

// --- sibling plugin CLI invocation ------------------------------------------

export interface GitPluginCliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  /** Parsed `{error:{kind,message}}` from stderr, when present. */
  error: { kind: string; message: string } | null;
}

/**
 * Spawn the git plugin CLI (platform-aware `bin/git` → `src/cli.ts` →
 * cargo target, #337) with a fully scrubbed env. Only read-only git-v1
 * commands may be passed — the association surface never invokes
 * mutations.
 */
export async function runGitPluginCli(
  root: string,
  args: string[],
  call: { socketPath: string; timeoutMs: number },
): Promise<GitPluginCliResult> {
  // Platform-aware entrypoint (#337): a committed bin/git is only used
  // when its format matches the host; src/cli.ts and cargo target outputs
  // are the fallbacks. `.ts` entrypoints run under Bun.
  const cliPath = await pluginCliPath(root, GIT_PLUGIN_ID);
  const isTs = cliPath.endsWith(".ts");
  const cliArgs = isTs
    ? [cliPath, ...args, "--socket", call.socketPath]
    : [...args, "--socket", call.socketPath];

  // Strip every ambient HERDR_* value (socket/session/plugin context
  // belongs to the CALLER, never the child), then pin the git plugin's
  // own dirs + id + the resolved socket (ADR-0013 env-pin pattern).
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined) continue;
    if (key.startsWith("HERDR_")) continue;
    env[key] = value;
  }
  const component = pluginPathComponent(GIT_PLUGIN_ID);
  env.HERDR_PLUGIN_STATE_DIR = path.join(herdrStateDir(), "plugins", component);
  env.HERDR_PLUGIN_CONFIG_DIR = path.join(herdrConfigDir(), "plugins", "config", component);
  env.HERDR_PLUGIN_ID = GIT_PLUGIN_ID;
  env.HERDR_SOCKET_PATH = call.socketPath;

  return new Promise((resolvePromise, reject) => {
    const child = spawn(isTs ? process.execPath : cliPath, cliArgs, {
      cwd: root,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      timeout: call.timeoutMs + 15_000,
    });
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
      let json: Record<string, unknown> | null = null;
      try {
        json = JSON.parse(stdout) as Record<string, unknown>;
      } catch {
        /* non-JSON output */
      }
      let error: GitPluginCliResult["error"] = null;
      try {
        const parsed = JSON.parse(stderr) as { error?: { kind?: unknown; message?: unknown } };
        if (typeof parsed.error?.kind === "string") {
          error = {
            kind: parsed.error.kind,
            message: typeof parsed.error.message === "string" ? parsed.error.message : "",
          };
        }
      } catch {
        /* stderr was not the contract error envelope */
      }
      resolvePromise({ status: code ?? -1, stdout, stderr, json, error });
    });
  });
}
