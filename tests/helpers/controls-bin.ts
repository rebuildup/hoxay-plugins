import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import { testEnv } from "./test-env";

/**
 * Locate a runnable rebuildup.controls native binary (Issue #324,
 * ADR-0035): the committed prebuilt `plugins/controls/bin/controls`
 * first, then cargo `target/debug`/`target/release` outputs, building
 * debug as a last resort. Shared by the native contract suite and the
 * diff-parity harness.
 */
let cached: string | undefined;

export function controlsBinary(): string {
  if (cached !== undefined) return cached;
  const repoRoot = path.join(import.meta.dir, "..", "..");
  const candidates = [
    path.join(repoRoot, "plugins", "controls", "bin", "controls"),
    path.join(repoRoot, "target", "debug", "controls"),
    path.join(repoRoot, "target", "release", "controls"),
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
  const build = spawnSync("cargo", ["build", "-p", "controls"], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 300_000,
  });
  const debugBin = path.join(repoRoot, "target", "debug", "controls");
  if (build.status === 0 && existsSync(debugBin)) {
    cached = debugBin;
    return debugBin;
  }
  throw new Error(
    `controls binary not runnable (bin/, target/debug, target/release all failed; ` +
      `cargo build -p controls exited ${build.status}): ${build.stderr?.slice(0, 400)}`,
  );
}
