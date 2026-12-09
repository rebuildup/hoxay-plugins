import { afterAll, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { testEnv } from "../harness/test-env";

/**
 * Regression tests for scripts/herdr-isolated.sh (program #503/#505):
 * verification isolation must be enforced by the execution substrate,
 * not by procedure. Covers the herdr socket pins, ambient HERDR_*
 * stripping, and the harness config/auth root pins
 * (CODEX_HOME / CLAUDE_CONFIG_DIR / PI_CODING_AGENT_DIR /
 * PI_CONFIG_DIR) that keep harnesses off real profiles.
 */

const SCRIPT = path.join(import.meta.dir, "..", "..", "scripts", "herdr-isolated.sh");
const dirs: string[] = [];

function tempRoot(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "herdr-iso-test-"));
  dirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

function run(args: string[], env: Record<string, string> = {}) {
  return spawnSync("bash", [SCRIPT, ...args], {
    encoding: "utf8",
    env: { ...testEnv(), HOME: process.env.HOME ?? "", ...env },
    timeout: 15_000,
  });
}

function envOf(session: string, extra: string[] = [], env: Record<string, string> = {}) {
  const root = tempRoot();
  const r = run([session, "--root", root, ...extra, "--", "env"], env);
  expect(r.status).toBe(0);
  return { root, out: r.stdout };
}

describe("herdr-isolated harness isolation (#505)", () => {
  test("pins harness config/auth roots under the isolation root", () => {
    const { root, out } = envOf("t1");
    for (const [key, rel] of [
      ["CODEX_HOME", "harness/codex"],
      ["CLAUDE_CONFIG_DIR", "harness/claude"],
      ["PI_CODING_AGENT_DIR", "harness/pi-agent"],
      ["PI_CONFIG_DIR", "harness/pi-config"],
    ] as const) {
      expect(out).toContain(`${key}=${root}/${rel}\n`);
    }
    // herdr pins still hold.
    expect(out).toContain(`HERDR_SOCKET_PATH=${root}/xdg-config/herdr/sessions/t1/herdr.sock`);
    expect(out).toContain(`XDG_CONFIG_HOME=${root}/xdg-config`);
  });

  test("strips ambient HERDR_* and overrides ambient harness roots", () => {
    const { root, out } = envOf("t2", [], {
      HERDR_SESSION: "live",
      HERDR_SOCKET_PATH: "/tmp/evil.sock",
      CODEX_HOME: "/Users/real/.codex",
      PI_CONFIG_DIR: "/Users/real/.omp",
    });
    expect(out).not.toContain("HERDR_SESSION=");
    expect(out).not.toContain("/tmp/evil.sock");
    // Ambient harness roots are overridden by the isolated pins — the
    // real profile dirs can never leak through the environment.
    expect(out).toContain(`CODEX_HOME=${root}/harness/codex\n`);
    expect(out).toContain(`PI_CONFIG_DIR=${root}/harness/pi-config\n`);
    expect(out).not.toContain("/Users/real/.codex");
    expect(out).not.toContain("/Users/real/.omp");
  });

  test("--no-harness-iso leaves harness env untouched", () => {
    const { out } = envOf("t3", ["--no-harness-iso"]);
    expect(out).not.toContain("CODEX_HOME=");
    expect(out).not.toContain("PI_CONFIG_DIR=");
    expect(out).toContain("HERDR_SOCKET_PATH="); // herdr isolation unaffected
  });

  test("--print-env reports the harness pins", () => {
    const root = tempRoot();
    const r = run(["t4", "--root", root, "--print-env"]);
    expect(r.status).toBe(0);
    expect(r.stdout).toContain(`PI_CONFIG_DIR=${root}/harness/pi-config`);
    expect(r.stdout).toContain(`CODEX_HOME=${root}/harness/codex`);
  });

  test("--seed-auth copies real auth into isolated roots one-way", () => {
    const { root } = envOf("t5", ["--seed-auth"]);
    // codex auth.json exists on this machine's real store; the copy must
    // land under the isolated CODEX_HOME and the real file must be intact.
    const realAuth = `${process.env.HOME}/.codex/auth.json`;
    const isoAuth = `${root}/harness/codex/auth.json`;
    if (existsSync(realAuth)) {
      expect(existsSync(isoAuth)).toBe(true);
      expect(readFileSync(isoAuth, "utf8")).toBe(readFileSync(realAuth, "utf8"));
    }
    // pi agent dir seed files.
    const piDir = `${root}/harness/pi-agent`;
    expect(existsSync(piDir)).toBe(true);
  });

  test("rejects invalid session names and unknown flags", () => {
    expect(run(["bad/name", "--", "true"]).status).toBe(2);
    expect(run(["ok", "--bogus", "--", "true"]).status).toBe(2);
    expect(run([]).status).not.toBe(0);
  });
});
