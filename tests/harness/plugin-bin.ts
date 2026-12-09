import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { testEnv } from "./test-env";

/**
 * Locate a runnable native plugin binary (ADR-0035): the committed
 * prebuilt `plugins/<name>/bin/<name>` first, then cargo
 * `target/debug`/`target/release` outputs, building debug as a last
 * resort. Shared by the native contract suites, cross-plugin tests,
 * and the diff-parity harness.
 */
export function pluginBinary(plugin: string): string {
  const repoRoot = path.join(import.meta.dir, "..", "..");
  const candidates = [
    path.join(repoRoot, "plugins", plugin, "bin", plugin),
    path.join(repoRoot, "target", "debug", plugin),
    path.join(repoRoot, "target", "release", plugin),
  ];
  for (const candidate of candidates) {
    if (!existsSync(candidate)) continue;
    const probe = spawnSync(candidate, ["capability"], {
      encoding: "utf8",
      env: testEnv(),
      timeout: 15_000,
    });
    if (probe.status === 0) return candidate;
  }
  const build = spawnSync("cargo", ["build", "-p", plugin], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 300_000,
  });
  const debugBin = path.join(repoRoot, "target", "debug", plugin);
  if (build.status === 0 && existsSync(debugBin)) return debugBin;
  throw new Error(
    `${plugin} binary not runnable (bin/, target/debug, target/release all failed; ` +
      `cargo build -p ${plugin} exited ${build.status}): ${build.stderr?.slice(0, 400)}`,
  );
}

const pluginRootCache = new Map<string, string>();

/**
 * Materialize a runnable plugin root for sibling-plugin delegation
 * tests: the committed `plugins/<name>/bin/<name>` prebuilt is
 * platform-specific, so tests that resolve a plugin root through
 * config overrides point them at THIS root whose `bin/<name>` links to
 * the platform-runnable binary from {@link pluginBinary}.
 *
 * The layout satisfies `isPluginRoot`-style checks:
 * `herdr-plugin.toml` containing `id = "rebuildup.<name>"` plus a
 * `bin/<name>` file. Cached per process — the binary path is stable.
 */
export function pluginRootFixture(plugin: string): string {
  const cached = pluginRootCache.get(plugin);
  if (cached !== undefined) return cached;
  const root = mkdtempSync(path.join(tmpdir(), `${plugin}-plugin-root-`));
  mkdirSync(path.join(root, "bin"), { recursive: true });
  const display = plugin.charAt(0).toUpperCase() + plugin.slice(1);
  writeFileSync(
    path.join(root, "herdr-plugin.toml"),
    [`id = "rebuildup.${plugin}"`, `name = "${display}"`, 'version = "0.0.0-test"', ""].join("\n"),
  );
  const binLink = path.join(root, "bin", plugin);
  const resolved = pluginBinary(plugin);
  try {
    symlinkSync(resolved, binLink);
  } catch {
    // Windows without symlink privilege: copy the runnable binary instead.
    copyFileSync(resolved, binLink);
  }
  // ADR-0037: bin/<name> may be the launcher script — materialize its
  // <name>-<target> payload siblings so the fixture root is runnable.
  for (const sib of readdirSync(path.dirname(resolved))) {
    if (!sib.startsWith(`${plugin}-`)) continue;
    const target = path.join(root, "bin", sib);
    try {
      symlinkSync(path.join(path.dirname(resolved), sib), target);
    } catch {
      copyFileSync(path.join(path.dirname(resolved), sib), target);
    }
  }
  pluginRootCache.set(plugin, root);
  return root;
}
