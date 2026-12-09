import { afterAll, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { type FakeHerdr, startFakeHerdr } from "../harness/fake-herdr";
import { pluginBinary } from "../harness/plugin-bin";
import { installStub } from "../harness/stub-bin";
import { joinPathEnv, testEnv } from "../harness/test-env";

/**
 * Contract tests for the NATIVE rebuildup.secrets plugin (Issue #327,
 * ADR-0035). The binary under test is resolved by {@link pluginBinary}:
 * committed `plugins/secrets/bin/secrets` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (secrets.test.ts,
 * secrets-stderr-sanitization.test.ts, secrets-tui.test.ts) at the
 * public-CLI boundary: capability/usage, resolve status matrix, run env
 * hand-off, inject surface creation against a fake herdr socket (wire
 * params asserted via recorded calls — values are the legal sink),
 * config --init, provider-stderr sanitization (#209), and the non-TTY
 * `tui` fallback + `tui open`. No real herdr session or Infisical
 * instance is touched; the provider is a stub `infisical` on PATH.
 */

const dirs: string[] = [];
const fakes: FakeHerdr[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "secrets-native-"));
  dirs.push(dir);
  return dir;
}

async function fake(over: Parameters<typeof startFakeHerdr>[0] = {}) {
  const f = await startFakeHerdr(over);
  fakes.push(f);
  return f;
}

afterAll(async () => {
  for (const f of fakes) await f.close();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

const FAKE_VALUE = "fake-secret-value-160-do-not-leak";

/** Stub `infisical` CLI: JSON output for known names, sentinels/errors otherwise. */
const INFISICAL_POSIX = `#!/bin/sh
if [ "$1" = "--version" ]; then echo "infisical version 0.0.0-fake"; exit 0; fi
name="$3"
case "$name" in
  *UNREACHABLE*) echo "connect ECONNREFUSED 10.0.0.1:443" >&2; exit 7 ;;
  *NOAUTH*) echo "error: 401 unauthorized: invalid token" >&2; exit 8 ;;
  *BROKEN*) exit 3 ;;
  *MISSING*) printf '[{"secretKey":"%s","secretValue":"*not found*"}]' "$name"; exit 0 ;;
  *) printf '[{"secretKey":"%s","secretValue":"${FAKE_VALUE}-%s"}]' "$name" "$name"; exit 0 ;;
esac
`;

const INFISICAL_TS = `const NL = String.fromCharCode(10);
const FAKE_VALUE = ${JSON.stringify(FAKE_VALUE)};
const args = process.argv.slice(2);
const name = args[2] ?? "";
if (args[0] === "--version") {
  process.stdout.write("infisical version 0.0.0-fake" + NL);
} else if (name.includes("UNREACHABLE")) {
  process.stderr.write("connect ECONNREFUSED 10.0.0.1:443" + NL);
  process.exitCode = 7;
} else if (name.includes("NOAUTH")) {
  process.stderr.write("error: 401 unauthorized: invalid token" + NL);
  process.exitCode = 8;
} else if (name.includes("BROKEN")) {
  process.exitCode = 3;
} else if (name.includes("MISSING")) {
  process.stdout.write(JSON.stringify([{ secretKey: name, secretValue: "*not found*" }]));
} else {
  process.stdout.write(
    JSON.stringify([{ secretKey: name, secretValue: FAKE_VALUE + "-" + name }]),
  );
}
`;

function writeFakeInfisical(dir: string): string {
  const binDir = path.join(dir, "bin");
  installStub(binDir, { name: "infisical", posix: INFISICAL_POSIX, windows: INFISICAL_TS });
  return binDir;
}

const BINDINGS = [
  { name: "alpha", env: "ALPHA_KEY", ref: "infisical:dev:/:ALPHA_SECRET" },
  { name: "beta", env: "BETA_KEY", ref: "infisical:dev:/team:BETA_SECRET" },
  { name: "missing", env: "MISSING_KEY", ref: "infisical:dev:/:MISSING_SECRET" },
  { name: "unreachable", env: "UNREACH_KEY", ref: "infisical:dev:/:UNREACHABLE_SECRET" },
  { name: "noauth", env: "NOAUTH_KEY", ref: "infisical:dev:/:NOAUTH_SECRET" },
  { name: "broken", env: "BROKEN_KEY", ref: "infisical:dev:/:BROKEN_SECRET" },
  { name: "bad-env", env: "HERDR_X", ref: "infisical:dev:/:BAD" },
  { name: "bad-ref", env: "BADREF_KEY", ref: "op://vault/item/field" },
];

function writeConfig(
  dir: string,
  bindings: unknown[] = BINDINGS,
  infisical: Record<string, unknown> = {
    domain: "https://infisical.test/api",
    projectId: "proj-test",
  },
): string {
  const configDir = path.join(dir, "config");
  mkdirSync(configDir, { recursive: true });
  writeFileSync(path.join(configDir, "config.json"), JSON.stringify({ infisical, bindings }));
  return configDir;
}

interface CliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  error: Record<string, unknown> | null;
}

function parseOut(stdout: string, stderr: string, status: number): CliResult {
  let json: Record<string, unknown> | null = null;
  let error: Record<string, unknown> | null = null;
  try {
    json = JSON.parse(stdout) as Record<string, unknown>;
  } catch {
    /* non-JSON stdout */
  }
  try {
    error = (JSON.parse(stderr) as { error?: Record<string, unknown> }).error ?? null;
  } catch {
    /* empty/non-JSON stderr */
  }
  return { status, stdout, stderr, json, error };
}

function runCli(
  args: string[],
  extra: Record<string, string> = {},
  stdin?: string,
): Promise<CliResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(pluginBinary("secrets"), args, {
      env: testEnv(extra),
      stdio: [stdin === undefined ? "ignore" : "pipe", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (c: Buffer) => {
      stdout += c.toString("utf8");
    });
    child.stderr?.on("data", (c: Buffer) => {
      stderr += c.toString("utf8");
    });
    child.stdin?.on("error", () => {});
    if (stdin !== undefined) child.stdin?.end(stdin);
    child.on("error", reject);
    child.on("close", (code) => resolve(parseOut(stdout, stderr, code ?? -1)));
  });
}

/** Full env: stub provider on PATH + isolated plugin dirs. */
function harness(bindings?: unknown[]): {
  configDir: string;
  env: Record<string, string>;
} {
  const dir = tempDir();
  const configDir = writeConfig(dir, bindings);
  const binDir = writeFakeInfisical(dir);
  return {
    configDir,
    env: testEnv({
      PATH: joinPathEnv(binDir),
      HERDR_PLUGIN_CONFIG_DIR: configDir,
      HERDR_PLUGIN_STATE_DIR: path.join(dir, "state"),
    }),
  };
}

// --- capability / usage ---------------------------------------------------------

describe("rebuildup.secrets capability", () => {
  test("reports provider, bindings metadata, and boundary — no values", async () => {
    const { configDir, env } = harness();
    const result = await runCli(["capability", "--config-dir", configDir], env);
    expect(result.status).toBe(0);
    expect(result.json?.contract).toBe("herdr-plugins.secrets/v1");
    expect(result.json?.command).toBe("capability");
    const provider = result.json?.provider as Record<string, unknown>;
    expect((provider.cli as Record<string, unknown>).available).toBe(true);
    const bindings = result.json?.bindings as Array<Record<string, unknown>>;
    // Valid declarations only, in config order; invalid ones are reported
    // separately under invalid_bindings.
    expect(bindings.map((b) => b.name)).toEqual([
      "alpha",
      "beta",
      "missing",
      "unreachable",
      "noauth",
      "broken",
    ]);
    const invalid = result.json?.invalid_bindings as Array<Record<string, unknown>>;
    expect(invalid.map((b) => b.name).sort()).toEqual(["bad-env", "bad-ref"]);
    expect(JSON.stringify(result.json)).not.toContain(FAKE_VALUE);
    expect(result.json?.mutation_commands).toEqual(["run", "inject", "config"]);
  });

  test("no args prints usage on stdout; unknown commands are usage errors", async () => {
    const bare = await runCli([]);
    expect(bare.status).toBe(0);
    expect(bare.stdout).toContain("Usage:");
    for (const args of [["bogus"], ["resolve"], ["run"], ["inject"]]) {
      const result = await runCli(args);
      expect(result.status).toBe(2);
      expect(result.error?.code).toBe("usage");
    }
    // `--binding` with no value and unknown flags are NOT usage errors:
    // the former is a config_error (unknown binding ""), the latter is
    // ignored into the passthrough arg list — both parity-verified.
    const noValue = await runCli(["resolve", "--binding"]);
    expect(noValue.status).toBe(1);
    expect(noValue.error?.kind).toBe("config_error");
    const ignored = await runCli(["config", "--bogus-flag"]);
    expect(ignored.status).toBe(0);
  });

  test("capability --probe reports reachability without values", async () => {
    const { configDir, env } = harness();
    const result = await runCli(["capability", "--config-dir", configDir, "--probe"], env);
    expect(result.status).toBe(0);
    const provider = result.json?.provider as Record<string, unknown>;
    const reachability = provider.reachability as Record<string, unknown>;
    expect(reachability.status).toBe("ok");
    expect(JSON.stringify(result.json)).not.toContain(FAKE_VALUE);
  });
});

// --- resolve ---------------------------------------------------------------------

describe("rebuildup.secrets resolve", () => {
  test("reports per-binding status and never emits values", async () => {
    const { configDir, env } = harness();
    const result = await runCli(
      [
        "resolve",
        "--config-dir",
        configDir,
        "--binding",
        "alpha",
        "--binding",
        "missing",
        "--binding",
        "unreachable",
        "--binding",
        "noauth",
        "--binding",
        "broken",
      ],
      env,
    );
    expect(result.status).toBe(1);
    const bindings = result.json?.bindings as Array<Record<string, unknown>>;
    const byName = new Map(bindings.map((b) => [b.name, b.status]));
    expect(byName.get("alpha")).toBe("resolved");
    expect(byName.get("missing")).toBe("unresolved");
    expect(byName.get("unreachable")).toBe("provider_unreachable");
    expect(byName.get("noauth")).toBe("auth_missing");
    expect(byName.get("broken")).toBe("provider_error");
    expect(result.stdout).not.toContain(FAKE_VALUE);
    expect(result.stderr).not.toContain(FAKE_VALUE);
  });

  test("all-resolved exits 0", async () => {
    const { configDir, env } = harness();
    const result = await runCli(
      ["resolve", "--config-dir", configDir, "--binding", "alpha", "--binding", "beta"],
      env,
    );
    expect(result.status).toBe(0);
    expect(result.json?.ok).toBe(true);
    expect(result.stdout).not.toContain(FAKE_VALUE);
  });

  test("unknown and invalid declared bindings are structured config errors", async () => {
    const { configDir, env } = harness();
    const unknown = await runCli(["resolve", "--config-dir", configDir, "--binding", "nope"], env);
    expect(unknown.status).toBe(1);
    expect(unknown.error?.kind).toBe("config_error");
    expect(String(unknown.error?.message)).toContain("unknown binding");
    const invalid = await runCli(
      ["resolve", "--config-dir", configDir, "--binding", "bad-env"],
      env,
    );
    expect(invalid.status).toBe(1);
    expect(invalid.error?.kind).toBe("config_error");
    expect(String(invalid.error?.message)).toContain("declared but invalid");
  });
});

// --- run -------------------------------------------------------------------------

describe("rebuildup.secrets run", () => {
  test("injects resolved values into the child env only", async () => {
    const { configDir, env } = harness();
    const script =
      'console.log("ALPHA=" + process.env.ALPHA_KEY); ' +
      'console.log("BETA=" + process.env.BETA_KEY); ' +
      'console.log("MISSING=" + process.env.MISSING_KEY);';
    const result = await runCli(
      [
        "run",
        "--config-dir",
        configDir,
        "--binding",
        "alpha",
        "--binding",
        "beta",
        "--",
        process.execPath,
        "-e",
        script,
      ],
      env,
    );
    expect(result.status).toBe(0);
    // The child is a legal sink: it sees the values.
    expect(result.stdout).toContain(`ALPHA=${FAKE_VALUE}-ALPHA_SECRET`);
    expect(result.stdout).toContain(`BETA=${FAKE_VALUE}-BETA_SECRET`);
    expect(result.stdout).toContain("MISSING=undefined");
  });

  test("resolution failure does not start the command", async () => {
    const { configDir, env } = harness();
    const marker = path.join(tempDir(), "should-not-exist");
    const result = await runCli(
      ["run", "--config-dir", configDir, "--binding", "missing", "--", "touch", marker],
      env,
    );
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("resolution_failed");
    expect(result.stderr).not.toContain(FAKE_VALUE);
    expect(existsSync(marker)).toBe(false);
  });

  test("spawn failure is a structured spawn_failed error", async () => {
    const { configDir, env } = harness();
    const result = await runCli(
      [
        "run",
        "--config-dir",
        configDir,
        "--binding",
        "alpha",
        "--",
        "/nonexistent/bin/secrets-native-xyz",
      ],
      env,
    );
    expect(result.status).toBe(1);
    expect(result.error?.kind).toBe("spawn_failed");
    expect(result.stderr).not.toContain(FAKE_VALUE);
  });
});

// --- inject (fake herdr socket) ----------------------------------------------------

describe("rebuildup.secrets inject", () => {
  test("workspace.create receives env map; CLI reports names only", async () => {
    const { configDir, env } = harness();
    const herdr = await fake();
    try {
      const result = await runCli(
        [
          "inject",
          "--config-dir",
          configDir,
          "--binding",
          "alpha",
          "--binding",
          "beta",
          "--surface",
          "workspace",
          "--cwd",
          tmpdir(),
        ],
        { ...env, HERDR_SOCKET_PATH: herdr.socketPath },
      );
      expect(result.status).toBe(0);
      expect(result.json?.ok).toBe(true);
      const injected = result.json?.injected as Record<string, unknown>;
      expect(injected.surface).toBe("workspace");
      expect((injected.env_names as string[]).sort()).toEqual(["ALPHA_KEY", "BETA_KEY"]);
      // Values must not appear anywhere in plugin output.
      expect(result.stdout).not.toContain(FAKE_VALUE);
      expect(result.stderr).not.toContain(FAKE_VALUE);
      // The socket call carried the values (legal sink) — verify server side.
      const create = herdr.calls.find((c) => c.method === "workspace.create");
      expect(create).toBeDefined();
      const sentEnv = create?.params.env as Record<string, string>;
      expect(sentEnv.ALPHA_KEY).toBe(`${FAKE_VALUE}-ALPHA_SECRET`);
      expect(sentEnv.BETA_KEY).toBe(`${FAKE_VALUE}-BETA_SECRET`);
    } finally {
      await herdr.close();
    }
  });

  test("tab and pane surfaces also accept env", async () => {
    const { configDir, env } = harness();
    const herdr = await fake();
    try {
      const tabResult = await runCli(
        [
          "inject",
          "--config-dir",
          configDir,
          "--binding",
          "alpha",
          "--surface",
          "tab",
          "--workspace",
          "ws-9",
        ],
        { ...env, HERDR_SOCKET_PATH: herdr.socketPath },
      );
      expect(tabResult.status).toBe(0);
      const tabCall = herdr.calls.find((c) => c.method === "tab.create");
      expect(tabCall?.params.workspace_id).toBe("ws-9");
      expect(((tabCall?.params.env ?? {}) as Record<string, string>).ALPHA_KEY).toBe(
        `${FAKE_VALUE}-ALPHA_SECRET`,
      );

      const paneResult = await runCli(
        [
          "inject",
          "--config-dir",
          configDir,
          "--binding",
          "alpha",
          "--surface",
          "pane",
          "--target-pane",
          "pane-1",
          "--direction",
          "down",
        ],
        { ...env, HERDR_SOCKET_PATH: herdr.socketPath },
      );
      expect(paneResult.status).toBe(0);
      const paneCall = herdr.calls.find((c) => c.method === "pane.split");
      expect(paneCall?.params.direction).toBe("down");
      expect(paneCall?.params.target_pane_id).toBe("pane-1");
      expect(((paneCall?.params.env ?? {}) as Record<string, string>).ALPHA_KEY).toBe(
        `${FAKE_VALUE}-ALPHA_SECRET`,
      );
    } finally {
      await herdr.close();
    }
  });

  test("resolution failure creates no surface", async () => {
    const { configDir, env } = harness();
    const herdr = await fake();
    try {
      const result = await runCli(
        ["inject", "--config-dir", configDir, "--binding", "missing", "--surface", "workspace"],
        { ...env, HERDR_SOCKET_PATH: herdr.socketPath },
      );
      expect(result.status).toBe(1);
      expect(result.stderr).toContain("resolution_failed");
      expect(
        herdr.calls.filter((c) => c.method.endsWith(".create") || c.method === "pane.split"),
      ).toEqual([]);
    } finally {
      await herdr.close();
    }
  });

  test("unreachable socket is an honest transport error, no kind leak", async () => {
    const { configDir, env } = harness();
    const result = await runCli(
      ["inject", "--config-dir", configDir, "--binding", "alpha", "--surface", "workspace"],
      { ...env, HERDR_SOCKET_PATH: path.join(tempDir(), "dead.sock") },
    );
    expect(result.status).toBe(1);
    expect(result.error?.code).toBe("error");
    expect(result.stdout).not.toContain(FAKE_VALUE);
    expect(result.stderr).not.toContain(FAKE_VALUE);
  });
});

// --- config ------------------------------------------------------------------------

describe("rebuildup.secrets config", () => {
  test("--init writes a starter config and refuses overwrite", async () => {
    const dir = tempDir();
    const configDir = path.join(dir, "cfg");
    const env = testEnv({
      HERDR_PLUGIN_CONFIG_DIR: configDir,
      HERDR_PLUGIN_STATE_DIR: path.join(dir, "state"),
      PATH: joinPathEnv(writeFakeInfisical(dir)),
    });
    const first = await runCli(["config", "--init"], env);
    expect(first.status).toBe(0);
    const file = path.join(configDir, "config.json");
    const written = JSON.parse(readFileSync(file, "utf8")) as Record<string, unknown>;
    expect(written.bindings).toEqual([]);
    const second = await runCli(["config", "--init"], env);
    expect(second.status).toBe(1);
  });

  test("config reports metadata and domain warnings without values", async () => {
    const { configDir, env } = harness();
    const result = await runCli(["config", "--config-dir", configDir], env);
    expect(result.status).toBe(0);
    expect(result.json?.command).toBe("config");
    expect(JSON.stringify(result.json)).not.toContain(FAKE_VALUE);
  });
});

// --- provider stderr sanitization (#170 negative fixture, #209) ---------------------

const LEAK_MARKER = "LEAKED-PROVIDER-STDERR-SECRET-9f8e7d";

/** Fake `infisical` that fails while echoing secret-shaped stderr. */
const LEAKY_INFI_POSIX = `#!/bin/sh
if [ "$1" = "--version" ]; then echo "infisical 0.0.0-fake"; exit 0; fi
echo "provider error: token=${LEAK_MARKER} request dump" >&2
exit 9
`;

const LEAKY_INFI_TS = `const NL = String.fromCharCode(10);
const args = process.argv.slice(2);
if (args[0] === "--version") {
  process.stdout.write("infisical 0.0.0-fake" + NL);
} else {
  process.stderr.write("provider error: token=${LEAK_MARKER} request dump" + NL);
  process.exitCode = 9;
}
`;

function leakyHarness(): { configDir: string; env: Record<string, string> } {
  const dir = tempDir();
  const configDir = writeConfig(dir, [
    { name: "a", env: "A_KEY", ref: "infisical:dev:/:A_SECRET" },
  ]);
  const binDir = path.join(dir, "bin");
  installStub(binDir, {
    name: "infisical",
    posix: LEAKY_INFI_POSIX,
    windows: LEAKY_INFI_TS,
  });
  return {
    configDir,
    env: testEnv({
      PATH: joinPathEnv(binDir),
      HERDR_PLUGIN_CONFIG_DIR: configDir,
      HERDR_PLUGIN_STATE_DIR: path.join(dir, "state"),
    }),
  };
}

/** The leak marker must not appear in ANY plugin output surface. */
function expectNoLeak(result: { stdout: string; stderr: string }): void {
  expect(result.stdout).not.toContain(LEAK_MARKER);
  expect(result.stderr).not.toContain(LEAK_MARKER);
}

describe("secrets provider stderr sanitization (#170 negative fixture, #209)", () => {
  test("resolve: provider stderr content never reaches detail or envelopes", async () => {
    const { configDir, env } = leakyHarness();
    const result = await runCli(["resolve", "--config-dir", configDir, "--binding", "a"], env);
    expect(result.status).toBe(1);
    expectNoLeak(result);
    const bindings = result.json?.bindings as Array<Record<string, unknown>>;
    expect(bindings[0]?.status).toBe("provider_error");
    expect(String(bindings[0]?.detail ?? "")).not.toContain(LEAK_MARKER);
  });

  test("run: resolution_failed envelope carries no provider stderr", async () => {
    const { configDir, env } = leakyHarness();
    const result = await runCli(
      ["run", "--config-dir", configDir, "--binding", "a", "--", process.execPath, "-e", "0"],
      env,
    );
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("resolution_failed");
    expectNoLeak(result);
  });

  test("inject: resolution_failed envelope carries no provider stderr", async () => {
    const { configDir, env } = leakyHarness();
    const result = await runCli(
      ["inject", "--config-dir", configDir, "--binding", "a", "--surface", "workspace"],
      env,
    );
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("resolution_failed");
    expectNoLeak(result);
  });

  test("capability --probe: reachability detail carries no provider stderr", async () => {
    const { configDir, env } = leakyHarness();
    const result = await runCli(["capability", "--config-dir", configDir, "--probe"], env);
    expect(result.status).toBe(0);
    expectNoLeak(result);
    const provider = result.json?.provider as Record<string, unknown>;
    const reachability = provider.reachability as Record<string, unknown>;
    expect(reachability.status).toBe("provider_error");
    if (typeof reachability.detail === "string") {
      expect(reachability.detail).not.toContain(LEAK_MARKER);
    }
  });
});

// --- tui (non-TTY fallback + open helper) --------------------------------------------

describe("rebuildup.secrets tui", () => {
  test("non-TTY stdin renders the plain binding list — metadata only", async () => {
    const { configDir, env } = harness();
    const result = await runCli(["tui"], {
      ...env,
      HERDR_PLUGIN_CONFIG_DIR: configDir,
    });
    expect(result.status).toBe(0);
    expect(result.stdout).toContain("alpha");
    expect(result.stdout).toContain("ALPHA_KEY");
    expect(result.stdout).not.toContain(FAKE_VALUE);
  });

  test("tui bogus is a usage error; tui --help prints usage", async () => {
    const bogus = await runCli(["tui", "bogus"]);
    expect(bogus.status).toBe(2);
    expect(bogus.stderr).toContain("unknown tui command");
    const help = await runCli(["tui", "--help"]);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("open");
    expect(help.stdout).toContain("main");
  });

  test("tui open calls plugin.pane.open against the ambient socket", async () => {
    const herdr = await fake();
    try {
      const result = await runCli(["tui", "open"], {
        HERDR_SOCKET_PATH: herdr.socketPath,
      });
      expect(result.status).toBe(0);
      const json = result.json as Record<string, unknown> | null;
      expect(json?.ok).toBe(true);
      const open = herdr.calls.find((c) => c.method === "plugin.pane.open");
      expect(open).toBeDefined();
      const params = open?.params as Record<string, unknown>;
      expect(params.plugin_id).toBe("rebuildup.secrets");
      expect(params.placement).toBe("tab");
    } finally {
      await herdr.close();
    }
  });

  test("tui open fails closed without an ambient target", async () => {
    const result = await runCli(["tui", "open"], {
      // No HERDR_SOCKET_PATH/HERDR_SESSION: mutation target resolution
      // must not fall back to the implicit default session socket.
      HERDR_SOCKET_PATH: "",
      HERDR_SESSION: "",
      XDG_CONFIG_HOME: path.join(tempDir(), "xdg-empty"),
    });
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("target_required");
  });
});
