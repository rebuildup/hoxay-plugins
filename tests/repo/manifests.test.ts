/**
 * Manifest conformance suite (#297 Wave-3 scope): every shipped
 * `plugins/<name>/herdr-plugin.toml` must satisfy the public manifest
 * contract — identity, versioning, platform declaration, and runnable
 * `./bin/<name>` command vectors for panes/actions/events/startup.
 *
 * This is the executable half of the "public manifest/API/schema"
 * deliverable: it fails CI when a manifest drifts from the shape herdr
 * consumes, before any plugin-specific contract test runs.
 */

import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";

const REPO_ROOT = path.join(import.meta.dir, "..", "..");
const PLUGINS_DIR = path.join(REPO_ROOT, "plugins");

const KNOWN_PLATFORMS = new Set(["linux", "macos", "windows"]);
const KNOWN_CONTEXTS = new Set(["pane", "workspace"]);
const KNOWN_PLACEMENTS = new Set(["tab"]);
const SEMVER_RE = /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/;

type Manifest = {
  id?: string;
  name?: string;
  version?: string;
  min_herdr_version?: string;
  description?: string;
  platforms?: string[];
  placement?: string;
  command?: string[];
  panes?: Array<Record<string, unknown>>;
  actions?: Array<Record<string, unknown>>;
  events?: Array<Record<string, unknown>>;
  startup?: Array<Record<string, unknown>>;
};

const pluginDirs = readdirSync(PLUGINS_DIR, { withFileTypes: true })
  .filter((d) => d.isDirectory())
  .map((d) => d.name)
  .sort();

function loadManifest(dir: string): Manifest {
  const file = path.join(PLUGINS_DIR, dir, "herdr-plugin.toml");
  const text = readFileSync(file, "utf8");
  return Bun.TOML.parse(text) as Manifest;
}

function isExecutableFile(p: string): boolean {
  try {
    const st = statSync(p);
    return st.isFile() && (st.mode & 0o111) !== 0;
  } catch {
    return false;
  }
}

/** Every command vector must start with the plugin's own `./bin/<name>`
 * launcher (ADR-0037) — never `bun`, never an absolute host path. */
function checkCommandVector(dir: string, where: string, command: unknown): string[] {
  const problems: string[] = [];
  if (!Array.isArray(command) || command.length === 0) {
    problems.push(`${where}: command must be a non-empty array`);
    return problems;
  }
  const argv = command as unknown[];
  const exe = argv[0];
  if (typeof exe !== "string" || !exe.startsWith("./bin/")) {
    problems.push(`${where}: command[0] must be a ./bin/ path, got ${JSON.stringify(exe)}`);
  } else {
    const binName = exe.slice("./bin/".length);
    if (binName !== dir) {
      problems.push(`${where}: command[0] ${exe} does not match plugin dir ${dir}`);
    }
    const binPath = path.join(PLUGINS_DIR, dir, "bin", binName);
    if (!isExecutableFile(binPath)) {
      problems.push(`${where}: ${exe} is not an executable file`);
    }
    // ADR-0037: the launcher dispatches to committed per-target payloads.
    // At least one payload must exist for a declared platform.
    const payloads = readdirSync(path.join(PLUGINS_DIR, dir, "bin")).filter((f) =>
      f.startsWith(`${binName}-`),
    );
    if (payloads.length === 0) {
      problems.push(`${where}: no committed payloads under bin/ (${binName}-<target>)`);
    }
  }
  for (const [i, arg] of argv.entries()) {
    if (typeof arg !== "string" || arg.length === 0) {
      problems.push(`${where}: command[${i}] must be a non-empty string`);
    }
  }
  return problems;
}

describe("plugin manifest conformance (#297)", () => {
  test("every plugins/*/herdr-plugin.toml parses and satisfies the schema", () => {
    const problems: string[] = [];
    expect(pluginDirs.length).toBeGreaterThanOrEqual(14);

    for (const dir of pluginDirs) {
      const m = loadManifest(dir);
      const at = `${dir}/herdr-plugin.toml`;

      // Identity
      if (m.id !== `rebuildup.${dir}`) {
        problems.push(`${at}: id ${JSON.stringify(m.id)} != rebuildup.${dir}`);
      }
      if (typeof m.name !== "string" || m.name.trim() === "") {
        problems.push(`${at}: missing name`);
      }
      if (typeof m.version !== "string" || !SEMVER_RE.test(m.version)) {
        problems.push(`${at}: version ${JSON.stringify(m.version)} is not semver`);
      }
      if (typeof m.min_herdr_version !== "string" || !SEMVER_RE.test(m.min_herdr_version)) {
        problems.push(`${at}: min_herdr_version missing/not semver`);
      }
      if (typeof m.description !== "string" || m.description.trim() === "") {
        problems.push(`${at}: missing description`);
      }

      // Platforms
      if (!Array.isArray(m.platforms) || m.platforms.length === 0) {
        problems.push(`${at}: platforms must be a non-empty array`);
      } else {
        for (const p of m.platforms) {
          if (!KNOWN_PLATFORMS.has(p)) {
            problems.push(`${at}: unknown platform ${JSON.stringify(p)}`);
          }
        }
      }

      // Top-level pane command (optional — CLI-only plugins omit it)
      if (m.command !== undefined) {
        if (m.placement !== undefined && !KNOWN_PLACEMENTS.has(m.placement)) {
          problems.push(`${at}: unknown placement ${JSON.stringify(m.placement)}`);
        }
        problems.push(...checkCommandVector(dir, `${at} command`, m.command));
      }

      // [[panes]]
      const paneIds = new Set<string>();
      for (const [i, pane] of (m.panes ?? []).entries()) {
        const where = `${at} panes[${i}]`;
        if (typeof pane.id !== "string" || pane.id === "") {
          problems.push(`${where}: missing id`);
        } else if (paneIds.has(pane.id)) {
          problems.push(`${where}: duplicate pane id ${pane.id}`);
        } else {
          paneIds.add(pane.id);
        }
        if (typeof pane.title !== "string" || pane.title === "") {
          problems.push(`${where}: missing title`);
        }
        problems.push(...checkCommandVector(dir, `${where} command`, pane.command));
      }

      // [[actions]]
      const actionIds = new Set<string>();
      for (const [i, action] of (m.actions ?? []).entries()) {
        const where = `${at} actions[${i}]`;
        if (typeof action.id !== "string" || action.id === "") {
          problems.push(`${where}: missing id`);
        } else if (actionIds.has(action.id)) {
          problems.push(`${where}: duplicate action id ${action.id}`);
        } else {
          actionIds.add(action.id);
        }
        if (typeof action.title !== "string" || action.title === "") {
          problems.push(`${where}: missing title`);
        }
        if (
          !Array.isArray(action.contexts) ||
          action.contexts.length === 0 ||
          action.contexts.some((c) => typeof c !== "string" || !KNOWN_CONTEXTS.has(c))
        ) {
          problems.push(`${where}: contexts must be a non-empty subset of ${[...KNOWN_CONTEXTS]}`);
        }
        problems.push(...checkCommandVector(dir, `${where} command`, action.command));
      }

      // [[events]] — herdr lifecycle hooks
      for (const [i, ev] of (m.events ?? []).entries()) {
        const where = `${at} events[${i}]`;
        if (typeof ev.on !== "string" || !ev.on.includes(".")) {
          problems.push(`${where}: missing/invalid 'on' event name`);
        }
        problems.push(...checkCommandVector(dir, `${where} command`, ev.command));
      }

      // [[startup]] — one-shot boot hooks
      for (const [i, st] of (m.startup ?? []).entries()) {
        problems.push(...checkCommandVector(dir, `${at} startup[${i}] command`, st.command));
      }
    }

    expect(problems).toEqual([]);
  });

  test("declared platforms have committed payloads", () => {
    // ADR-0037 payload naming: bin/<name>-<target-triple>. The manifest
    // platform list is coarse (linux/macos/windows); require at least one
    // payload per declared OS family.
    const problems: string[] = [];
    for (const dir of pluginDirs) {
      const m = loadManifest(dir);
      const binDir = path.join(PLUGINS_DIR, dir, "bin");
      const payloads = readdirSync(binDir).filter(
        (f) => f === `${dir}.exe` || f.startsWith(`${dir}-`),
      );
      const hasDarwin = payloads.some((f) => f.includes("apple-darwin"));
      const hasLinux = payloads.some((f) => f.includes("linux-gnu"));
      const hasWindows = payloads.some((f) => f.endsWith(".exe"));
      const platforms = (m.platforms ?? []) as string[];
      if (platforms.includes("macos") && !hasDarwin) {
        problems.push(`${dir}: platforms declares macos but no *-apple-darwin payload`);
      }
      if (platforms.includes("linux") && !hasLinux) {
        problems.push(`${dir}: platforms declares linux but no *-linux-gnu payload`);
      }
      if (platforms.includes("windows") && !hasWindows) {
        problems.push(`${dir}: platforms declares windows but no .exe payload`);
      }
    }
    expect(problems).toEqual([]);
  });
});
