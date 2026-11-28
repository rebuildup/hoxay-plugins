import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import { testEnv } from "./test-env";

/**
 * Locate a runnable rebuildup.artifacts native binary (Issue #325,
 * ADR-0035): the committed prebuilt `plugins/artifacts/bin/artifacts`
 * first, then cargo `target/debug`/`target/release` outputs, building
 * debug as a last resort. Shared by the native contract suite and the
 * diff-parity harness.
 */
export function artifactsBinary(): string {
  const repoRoot = path.join(import.meta.dir, "..", "..");
  const candidates = [
    path.join(repoRoot, "plugins", "artifacts", "bin", "artifacts"),
    path.join(repoRoot, "target", "debug", "artifacts"),
    path.join(repoRoot, "target", "release", "artifacts"),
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
  const build = spawnSync("cargo", ["build", "-p", "artifacts"], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 300_000,
  });
  const debugBin = path.join(repoRoot, "target", "debug", "artifacts");
  if (build.status === 0 && existsSync(debugBin)) return debugBin;
  throw new Error(
    `artifacts binary not runnable (bin/, target/debug, target/release all failed; ` +
      `cargo build -p artifacts exited ${build.status}): ${build.stderr?.slice(0, 400)}`,
  );
}
