import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import { testEnv } from "./test-env";

/**
 * Locate a runnable rebuildup.sessions native binary (Issue #474,
 * ADR-0035/ADR-0040): the committed prebuilt
 * `plugins/sessions/bin/sessions` first, then cargo
 * `target/debug`/`target/release` outputs, building debug as a last
 * resort. Shared by the native contract suite.
 */
let cached: string | null = null;

export function sessionsBinary(): string {
  if (cached !== null) return cached;
  const repoRoot = path.join(import.meta.dir, "..", "..");
  const candidates = [
    path.join(repoRoot, "plugins", "sessions", "bin", "sessions"),
    path.join(repoRoot, "target", "debug", "sessions"),
    path.join(repoRoot, "target", "release", "sessions"),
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
  const build = spawnSync("cargo", ["build", "-p", "sessions"], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 300_000,
  });
  const debugBin = path.join(repoRoot, "target", "debug", "sessions");
  if (build.status === 0 && existsSync(debugBin)) {
    cached = debugBin;
    return debugBin;
  }
  throw new Error(
    `sessions binary not runnable (bin/, target/debug, target/release all failed; ` +
      `cargo build -p sessions exited ${build.status}): ${build.stderr?.slice(0, 400)}`,
  );
}
