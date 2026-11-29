import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import { testEnv } from "./test-env";

/**
 * Locate a runnable rebuildup.mcp native binary (Issue #332,
 * ADR-0035): the committed prebuilt `plugins/mcp/bin/mcp` first, then
 * cargo `target/debug`/`target/release` outputs, building debug as a
 * last resort. Shared by the native contract suite and the
 * diff-parity harness.
 */
let cached: string | null = null;

export function mcpBinary(): string {
  if (cached !== null) return cached;
  const repoRoot = path.join(import.meta.dir, "..", "..");
  const candidates = [
    path.join(repoRoot, "plugins", "mcp", "bin", "mcp"),
    path.join(repoRoot, "target", "debug", "mcp"),
    path.join(repoRoot, "target", "release", "mcp"),
  ];
  for (const candidate of candidates) {
    if (!existsSync(candidate)) continue;
    const probe = spawnSync(candidate, ["capability"], {
      encoding: "utf8",
      env: testEnv(),
      timeout: 15_000,
    });
    if (probe.status === 0) {
      cached = candidate;
      return candidate;
    }
  }
  const build = spawnSync("cargo", ["build", "-p", "mcp"], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 300_000,
  });
  const debugBin = path.join(repoRoot, "target", "debug", "mcp");
  if (build.status === 0 && existsSync(debugBin)) {
    cached = debugBin;
    return debugBin;
  }
  throw new Error(
    `mcp binary not runnable (bin/, target/debug, target/release all failed; ` +
      `cargo build -p mcp exited ${build.status}): ${build.stderr?.slice(0, 400)}`,
  );
}
