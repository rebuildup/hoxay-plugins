/**
 * Cross-plugin root resolution for rebuildup.textgen (Issue #109, T3).
 *
 * Sibling plugins (`rebuildup.git`, `rebuildup.usage`) are consumed only
 * through their public plugin-root CLI contracts — never their state
 * files (same pattern as usage→conversations, ADR-0013). The root is
 * resolved from an explicit override, the sibling `../<name>` directory,
 * or `herdr plugin list --json`.
 *
 * Extracted from gitcontext.ts (#108) so the quota guard (#109) reuses
 * the identical discovery rules instead of duplicating them.
 */

import { spawn } from "node:child_process";
import path from "node:path";
import {
  discoverViaHerdr,
  isPluginRoot,
  pluginCliPath,
  pluginDirName,
  pluginDirs,
} from "../../../packages/herdr-client/src/index";

export { pluginDirName };

/** This plugin's own root (plugins/textgen). */
function pluginRoot(): string {
  const envRoot = process.env.HERDR_PLUGIN_ROOT;
  if (envRoot && envRoot !== "") return envRoot;
  // src/pluginroot.ts → plugins/textgen
  return path.resolve(import.meta.dir, "..");
}

export type PluginRootResolution =
  | { ok: true; root: string; via: "override" | "sibling" | "herdr-plugin-list" }
  | { ok: false; error: string };

// Native layout (ADR-0035) and legacy TS layout both mark a usable plugin
// root; the manifest is mandatory for this consumer (#337 shared check).
const ROOT_CHECK = { requireManifest: true } as const;

/**
 * Resolve a sibling plugin's root. Never throws — failures are reported
 * structurally so callers can degrade to warnings.
 */
export async function resolvePluginRoot(
  pluginId: string,
  explicit?: string,
): Promise<PluginRootResolution> {
  if (explicit !== undefined && explicit !== "") {
    const candidate = path.resolve(explicit);
    if (await isPluginRoot(candidate, pluginId, ROOT_CHECK)) {
      return { ok: true, root: candidate, via: "override" };
    }
    return {
      ok: false,
      error: `plugin root ${candidate} is not a ${pluginId} plugin`,
    };
  }
  const sibling = path.resolve(pluginRoot(), "..", pluginDirName(pluginId));
  if (await isPluginRoot(sibling, pluginId, ROOT_CHECK)) {
    return { ok: true, root: sibling, via: "sibling" };
  }
  const discovered = await discoverViaHerdr(pluginId);
  if (discovered !== null && (await isPluginRoot(discovered, pluginId, ROOT_CHECK))) {
    return { ok: true, root: discovered, via: "herdr-plugin-list" };
  }
  return {
    ok: false,
    error:
      `${pluginId} plugin not found; install it or pass an explicit root ` +
      "(resolution: override → sibling → herdr plugin list)",
  };
}

// --- sibling plugin CLI invocation ---------------------------------------------

export interface PluginCliRunResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
}

export interface PluginCliCallOptions {
  session?: string | undefined;
  socketPath?: string | undefined;
  timeoutMs?: number | undefined;
}

/**
 * Run one sibling-plugin CLI command (`bun <root>/src/cli.ts …`). The
 * child env is scrubbed of this plugin's HERDR_PLUGIN_* values (they
 * belong to rebuildup.textgen and must never redirect the child's state
 * resolution) and pinned to the *target* plugin's dirs — the same
 * cross-plugin pattern as usage→conversations (ADR-0013).
 */
export async function runPluginCli(
  root: string,
  pluginId: string,
  args: string[],
  call: PluginCliCallOptions,
): Promise<PluginCliRunResult> {
  // Platform-aware entrypoint (#337): committed bin/<name> only when its
  // format matches the host; src/cli.ts and cargo target outputs are the
  // fallbacks. `.ts` entrypoints run under bun.
  const cliPath = await pluginCliPath(root, pluginId);
  const isTs = cliPath.endsWith(".ts");
  const cliArgs = isTs ? [cliPath, ...args] : [...args];
  if (call.session !== undefined) cliArgs.push("--session", call.session);
  if (call.socketPath !== undefined) cliArgs.push("--socket", call.socketPath);
  if (call.timeoutMs !== undefined) cliArgs.push("--timeout", String(call.timeoutMs));

  const dirs = pluginDirs(pluginId);
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined) continue;
    if (
      key === "HERDR_PLUGIN_STATE_DIR" ||
      key === "HERDR_PLUGIN_CONFIG_DIR" ||
      key === "HERDR_PLUGIN_ID" ||
      key === "HERDR_PLUGIN_ROOT" ||
      key === "HERDR_PLUGIN_CONTEXT_JSON" ||
      key === "HERDR_PANE_ID"
    ) {
      continue;
    }
    env[key] = value;
  }
  env.HERDR_PLUGIN_STATE_DIR = dirs.stateDir;
  env.HERDR_PLUGIN_CONFIG_DIR = dirs.configDir;
  env.HERDR_PLUGIN_ID = pluginId;

  return new Promise((resolve, reject) => {
    const child = spawn(isTs ? process.execPath : cliPath, cliArgs, {
      cwd: root,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      timeout: (call.timeoutMs ?? 30_000) + 15_000,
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
      resolve({ status: code ?? -1, stdout, stderr, json });
    });
  });
}
