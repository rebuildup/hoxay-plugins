/**
 * Shared sibling-plugin root + entrypoint resolution (ADR-0035, #337).
 *
 * Every cross-plugin consumer (mcp, projects, textgen, handoff) resolves
 * a sibling plugin the same way:
 *   1. an explicit override (env var or argument — caller-owned),
 *   2. the sibling `plugins/<name>` directory,
 *   3. `herdr plugin list --json` discovery.
 *
 * and picks the CLI entrypoint the same way:
 *   1. `bin/<name>` when it is runnable on this host — magic bytes must
 *      match the host OS (ELF/Mach-O/PE) or be a self-dispatching
 *      launcher script, so a committed macOS arm64 Mach-O is never
 *      spawned on Linux (ENOEXEC),
 *   2. `src/cli.ts` (legacy Bun entrypoint),
 *   3. cargo `target/{debug,release}/<name>` — repo checkouts only,
 *      host-built, for platforms without a prebuilt `bin/`.
 *
 * Env-pinning policy for the spawned child (which HERDR_* vars are
 * stripped, which dirs are pinned) stays with each caller — only the
 * filesystem/discovery primitives live here.
 */

import { spawn } from "node:child_process";
import { open, readFile, stat } from "node:fs/promises";
import path from "node:path";

/** `rebuildup.<name>` → sibling directory/binary name `<name>`. */
export function pluginDirName(pluginId: string): string {
  const dot = pluginId.indexOf(".");
  return dot === -1 ? pluginId : pluginId.slice(dot + 1);
}

/**
 * Does `dir` look like a plugin root for `pluginId`?
 *
 * Entrypoint signal: `bin/<name>` or `src/cli.ts` must exist as a file.
 * Manifest: when `herdr-plugin.toml` exists it must contain
 * `id = "<pluginId>"`. With `requireManifest` the manifest is mandatory
 * (stricter discovery for consumers that must not accept bare CLI
 * directories); otherwise a missing manifest is tolerated and the CLI
 * entrypoint alone is enough signal.
 */
export async function isPluginRoot(
  dir: string,
  pluginId: string,
  options: { requireManifest?: boolean } = {},
): Promise<boolean> {
  try {
    const name = pluginDirName(pluginId);
    const bin = await stat(path.join(dir, "bin", name)).catch(() => null);
    const cli =
      bin?.isFile() === true ? bin : await stat(path.join(dir, "src", "cli.ts")).catch(() => null);
    if (cli === null || !cli.isFile()) return false;
    const tomlPath = path.join(dir, "herdr-plugin.toml");
    const toml = await stat(tomlPath).catch(() => null);
    if (toml === null || !toml.isFile()) return options.requireManifest !== true;
    const text = await readFile(tomlPath, "utf8");
    return text.includes(`id = "${pluginId}"`);
  } catch {
    return false;
  }
}

/** `herdr plugin list --json` → plugin_root for the plugin id. */
export async function discoverViaHerdr(pluginId: string): Promise<string | null> {
  const herdrBin = process.env.HERDR_BIN_PATH || "herdr";
  const stdout = await new Promise<string | null>((resolve) => {
    const child = spawn(herdrBin, ["plugin", "list", "--json"], {
      stdio: ["ignore", "pipe", "ignore"],
      timeout: 15_000,
    });
    let out = "";
    child.stdout.on("data", (chunk: Buffer) => {
      out += chunk.toString("utf8");
    });
    child.on("error", () => resolve(null));
    child.on("close", (code) => resolve(code === 0 ? out : null));
  });
  if (stdout === null) return null;
  try {
    const parsed = JSON.parse(stdout) as unknown;
    const list = Array.isArray(parsed)
      ? parsed
      : ((parsed as { plugins?: unknown[] }).plugins ?? []);
    for (const entry of list) {
      if (typeof entry !== "object" || entry === null) continue;
      const e = entry as Record<string, unknown>;
      const id = e.plugin_id ?? e.id;
      const root = e.plugin_root ?? e.root;
      if (id === pluginId && typeof root === "string" && root !== "") {
        return root;
      }
    }
  } catch {
    return null;
  }
  return null;
}

export type NativeFormat = "elf" | "macho" | "pe" | "other";

/** Classify a file's executable format from its magic bytes. */
export async function nativeFormat(file: string): Promise<NativeFormat> {
  const handle = await open(file, "r").catch(() => null);
  if (handle === null) return "other";
  try {
    const buf = Buffer.alloc(4);
    const { bytesRead } = await handle.read(buf, 0, 4, 0);
    if (bytesRead < 4) return "other";
    // ELF (Linux/BSD): 7f 45 4c 46
    if (buf[0] === 0x7f && buf[1] === 0x45 && buf[2] === 0x4c && buf[3] === 0x46) {
      return "elf";
    }
    // Mach-O 32/64 both endiannesses + fat binaries.
    const be = buf.readUInt32BE(0);
    const le = buf.readUInt32LE(0);
    if (
      be === 0xfeedface ||
      be === 0xfeedfacf ||
      be === 0xcafebabe ||
      be === 0xcafebabf ||
      le === 0xfeedface ||
      le === 0xfeedfacf ||
      le === 0xbebafeca
    ) {
      return "macho";
    }
    // PE/COFF (Windows): 'MZ'.
    if (buf[0] === 0x4d && buf[1] === 0x5a) return "pe";
    return "other";
  } finally {
    await handle.close();
  }
}

/**
 * A committed `bin/<name>` is only usable when its format matches the
 * host OS — the repo ships per-verified-platform binaries (ADR-0035),
 * so e.g. a macOS arm64 Mach-O must not be spawned on Linux (ENOEXEC).
 * Scripts/launchers (`other`, e.g. the ADR-0035 uname-dispatch shim)
 * dispatch themselves and stay runnable.
 */
export async function isRunnableNative(file: string): Promise<boolean> {
  const info = await stat(file).catch(() => null);
  if (info?.isFile() !== true) return false;
  const format = await nativeFormat(file);
  if (format === "other") return true;
  if (process.platform === "darwin") return format === "macho";
  if (process.platform === "win32") return format === "pe";
  return format === "elf";
}

/**
 * Entrypoint selection for a resolved plugin root:
 *   1. `bin/<name>` when it is a native binary for this platform (or a
 *      self-dispatching launcher script),
 *   2. `src/cli.ts` (legacy Bun entrypoint),
 *   3. cargo `target/{debug,release}/<name>` — repo-checkouts only,
 *      host-built, used on platforms where no prebuilt binary exists
 *      yet (e.g. Linux CI consuming a macOS-only `bin/`).
 *
 * The final fallback returns the `src/cli.ts` path even when absent so
 * callers keep their existing "spawn and let it fail" semantics.
 */
export async function pluginCliPath(root: string, pluginId: string): Promise<string> {
  const name = pluginDirName(pluginId);
  const bin = path.join(root, "bin", name);
  if (await isRunnableNative(bin)) return bin;
  const tsCli = path.join(root, "src", "cli.ts");
  const tsInfo = await stat(tsCli).catch(() => null);
  if (tsInfo?.isFile() === true) return tsCli;
  const targetRoot = path.resolve(root, "..", "..", "target");
  for (const profile of ["debug", "release"]) {
    const candidate = path.join(targetRoot, profile, name);
    if (await isRunnableNative(candidate)) return candidate;
  }
  return tsCli;
}
