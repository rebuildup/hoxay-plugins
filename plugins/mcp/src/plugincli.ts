/**
 * Sibling-plugin CLI access for `rebuildup.mcp` (ADR-0025 §3,
 * ADR-0013 env-pin pattern).
 *
 * Plugin contract surfaces (conversations/git/projects/usage, later
 * controls/handoff) are consumed by spawning the sibling plugin's
 * `src/cli.ts` under Bun — never by reading its state files. The
 * plugin root resolves from:
 *   1. per-plugin env override (`HERDR_MCP_ROOT_<NAME>`),
 *   2. the sibling `plugins/<name>` directory (repo + managed layout),
 *   3. `herdr plugin list --json` discovery.
 *
 * The child env pins `HERDR_PLUGIN_STATE_DIR`/`HERDR_PLUGIN_CONFIG_DIR`
 * to the *target* plugin's dirs and `HERDR_PLUGIN_ID` to its id; all
 * ambient `HERDR_PLUGIN_*` values (which belong to rebuildup.mcp or an
 * outer plugin context) plus pane-scoped env are stripped so they
 * cannot redirect the child's state or pane context. The resolved
 * socket is passed explicitly via `--socket` and `HERDR_SOCKET_PATH`.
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

/** Plugin contracts the MCP read surface consumes (T2, #138). */
export const READ_PLUGIN_CONTRACTS = {
  "rebuildup.conversations": "herdr-plugins.conversations/v1",
  "rebuildup.git": "herdr-plugins.git/v1",
  "rebuildup.projects": "herdr-plugins.projects/v1",
  "rebuildup.usage": "herdr-plugins.usage/v1",
} as const;

/** Plugin contracts consumed by the MCP mutation surface (T3, #139). */
export const MUTATION_PLUGIN_CONTRACTS = {
  "rebuildup.controls": "herdr-plugins.controls/v1",
  "rebuildup.handoff": "herdr-plugins.handoff/v1",
} as const;

export type PluginId = keyof typeof READ_PLUGIN_CONTRACTS | keyof typeof MUTATION_PLUGIN_CONTRACTS;

/** Env override for tests/managed installs: `HERDR_MCP_ROOT_GIT` etc. */
function overrideEnvVar(pluginId: string): string {
  return `HERDR_MCP_ROOT_${pluginDirName(pluginId).toUpperCase().replace(/-/g, "_")}`;
}

/** This plugin's own root (plugins/mcp). */
function mcpPluginRoot(): string {
  const envRoot = process.env.HERDR_PLUGIN_ROOT;
  if (envRoot !== undefined && envRoot !== "") return envRoot;
  // src/plugincli.ts → plugins/mcp
  return path.resolve(import.meta.dir, "..");
}

function defaultStateDir(pluginId: string): string {
  return path.join(herdrStateDir(), "plugins", pluginPathComponent(pluginId));
}

function defaultConfigDir(pluginId: string): string {
  return path.join(herdrConfigDir(), "plugins", "config", pluginPathComponent(pluginId));
}

export interface PluginSource {
  plugin_root: string;
  cli_path: string;
  state_dir: string;
  config_dir: string;
  resolved_via: "override" | "sibling" | "herdr-plugin-list";
}

export type ResolvePluginResult =
  | { ok: true; source: PluginSource }
  | { ok: false; kind: "plugin_unavailable"; error: string };

/**
 * Resolve a sibling plugin's root + its state/config dirs. Never
 * throws; failures are structured (`plugin_unavailable`) for the tool
 * error envelope and `herdr_capability` reporting.
 */
export async function resolvePluginSource(pluginId: string): Promise<ResolvePluginResult> {
  const override = process.env[overrideEnvVar(pluginId)];
  let root: string | null = null;
  let resolvedVia: PluginSource["resolved_via"] = "override";

  if (override !== undefined && override !== "") {
    const candidate = path.resolve(override);
    if (await isPluginRoot(candidate, pluginId)) {
      root = candidate;
    } else {
      return {
        ok: false,
        kind: "plugin_unavailable",
        error: `${overrideEnvVar(pluginId)}=${candidate} is not a ${pluginId} plugin root`,
      };
    }
  } else {
    const sibling = path.resolve(mcpPluginRoot(), "..", pluginDirName(pluginId));
    if (await isPluginRoot(sibling, pluginId)) {
      root = sibling;
      resolvedVia = "sibling";
    } else {
      const discovered = await discoverViaHerdr(pluginId);
      if (discovered !== null && (await isPluginRoot(discovered, pluginId))) {
        root = discovered;
        resolvedVia = "herdr-plugin-list";
      }
    }
  }

  if (root === null) {
    return {
      ok: false,
      kind: "plugin_unavailable",
      error: `${pluginId} plugin not found; install it or set ${overrideEnvVar(pluginId)}`,
    };
  }

  return {
    ok: true,
    source: {
      plugin_root: root,
      cli_path: await pluginCliPath(root, pluginId),
      state_dir: defaultStateDir(pluginId),
      config_dir: defaultConfigDir(pluginId),
      resolved_via: resolvedVia,
    },
  };
}

export interface PluginCliResult {
  /** Process exit code (null when the spawn itself failed). */
  status: number | null;
  /** Parsed stdout JSON document, or null when stdout was not JSON. */
  json: Record<string, unknown> | null;
  stderr: string;
}

export interface RunPluginOptions {
  /** Resolved herdr socket path; passed to the child as `--socket`. */
  socketPath: string;
  /** Wall-clock budget for the child process (default 60s). */
  timeoutMs?: number | undefined;
}

/**
 * Spawn a sibling plugin CLI with env-pinned plugin dirs. The child
 * always receives `--socket <resolved>` appended to `args` (every
 * sibling CLI accepts it) plus `HERDR_SOCKET_PATH` for consistency.
 */
export type PluginRunResult =
  | { ok: true; source: PluginSource; result: PluginCliResult }
  | { ok: false; kind: "plugin_unavailable"; error: string };

export async function runPluginCli(
  pluginId: PluginId,
  args: string[],
  options: RunPluginOptions,
): Promise<PluginRunResult> {
  const resolved = await resolvePluginSource(pluginId);
  if (!resolved.ok) return resolved;
  const { source } = resolved;

  // Child env: strip every ambient HERDR_PLUGIN_* value (state/config/
  // root/id/context belong to rebuildup.mcp or an outer plugin
  // context) and pane-scoped identity, then pin the target plugin's
  // dirs + id and the resolved socket (ADR-0013 env-pin pattern).
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined) continue;
    if (key.startsWith("HERDR_PLUGIN_")) continue;
    if (key === "HERDR_PANE_ID" || key === "HERDR_WORKSPACE_ID" || key === "HERDR_TAB_ID") {
      continue;
    }
    env[key] = value;
  }
  env.HERDR_PLUGIN_STATE_DIR = source.state_dir;
  env.HERDR_PLUGIN_CONFIG_DIR = source.config_dir;
  env.HERDR_PLUGIN_ID = pluginId;
  env.HERDR_SOCKET_PATH = options.socketPath;

  const cliArgs = [...args, "--socket", options.socketPath];
  const timeoutMs = options.timeoutMs ?? 60_000;

  const result = await new Promise<PluginCliResult>((resolvePromise, reject) => {
    // `.ts` entrypoints run under Bun; a native `bin/` path spawns directly.
    const isTs = source.cli_path.endsWith(".ts");
    const child = spawn(
      isTs ? process.execPath : source.cli_path,
      isTs ? [source.cli_path, ...cliArgs] : cliArgs,
      {
        cwd: source.plugin_root,
        env,
        stdio: ["ignore", "pipe", "pipe"],
        timeout: timeoutMs + 10_000,
      },
    );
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
      resolvePromise({ status: code, json, stderr });
    });
  });

  return { ok: true, source, result };
}
