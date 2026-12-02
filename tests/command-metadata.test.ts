import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { artifactsBinary } from "./helpers/artifacts-bin";
import { automationsBinary } from "./helpers/automations-bin";
import { checkpointsBinary } from "./helpers/checkpoints-bin";
import { controlsBinary } from "./helpers/controls-bin";
import { conversationsBinary } from "./helpers/conversations-bin";
import { gitBinary } from "./helpers/git-bin";
import { handoffBinary } from "./helpers/handoff-bin";
import { inboxBinary } from "./helpers/inbox-bin";
import { machinesBinary } from "./helpers/machines-bin";
import { projectsBinary } from "./helpers/projects-bin";
import { secretsBinary } from "./helpers/secrets-bin";
import { sessionsBinary } from "./helpers/sessions-bin";
import { testEnv } from "./helpers/test-env";
import { textgenBinary } from "./helpers/textgen-bin";
import { usageBinary } from "./helpers/usage-bin";

/**
 * `command_metadata` coverage contract (#263 → shared policy #297/C1,
 * docs/contracts/README.md "Capability advertisement policy").
 *
 * Every CLI plugin's `capability` document MUST describe every
 * advertised command in `command_metadata`, keyed by the same names
 * as `commands`/`mutation_commands` (subcommand-scoped mutations use
 * the `"<cmd> <sub>"` form). `kind` MUST agree with
 * `mutation_commands` membership; mutations are never `coalesce`;
 * metadata keys stay inside the advertised surface (plus `help`,
 * which every CLI answers even when not listed). `mcp` is exempt —
 * it is a stdio MCP server with per-tool `access`/`read_only` gating
 * documented in docs/contracts/mcp-v1.md.
 *
 * The suite spawns each shipped native binary's `capability` command
 * black-box, so it survives implementation changes unchanged.
 */

interface CommandMetadata {
  kind?: string;
  idempotent?: boolean;
  coalesce?: boolean;
  freshness?: string;
  invalidation?: string;
}

const PLUGINS: Record<string, () => string> = {
  "rebuildup.artifacts": artifactsBinary,
  "rebuildup.automations": automationsBinary,
  "rebuildup.checkpoints": checkpointsBinary,
  "rebuildup.controls": controlsBinary,
  "rebuildup.conversations": conversationsBinary,
  "rebuildup.git": gitBinary,
  "rebuildup.handoff": handoffBinary,
  "rebuildup.inbox": inboxBinary,
  "rebuildup.machines": machinesBinary,
  "rebuildup.projects": projectsBinary,
  "rebuildup.secrets": secretsBinary,
  "rebuildup.sessions": sessionsBinary,
  "rebuildup.textgen": textgenBinary,
  "rebuildup.usage": usageBinary,
};

describe("command_metadata coverage (#263)", () => {
  for (const [plugin, binary] of Object.entries(PLUGINS)) {
    test(`${plugin} capability covers commands/mutation_commands`, () => {
      const bin = binary();
      const proc = spawnSync(bin, ["capability"], {
        encoding: "utf8",
        env: testEnv(),
        timeout: 30_000,
      });
      expect(proc.status).toBe(0);
      const doc = JSON.parse(proc.stdout) as {
        plugin?: string;
        commands?: string[];
        mutation_commands?: string[];
        command_metadata?: Record<string, CommandMetadata>;
      };
      expect(doc.plugin).toBe(plugin);

      const commands = doc.commands ?? [];
      const mutations = new Set(doc.mutation_commands ?? []);
      const meta = doc.command_metadata;
      expect(meta).toBeDefined();
      const entries = Object.entries(meta ?? {});
      expect(entries.length).toBeGreaterThan(0);

      // No metadata for commands outside the advertised surface.
      const advertised = new Set([...commands, ...mutations, "help"]);
      for (const key of Object.keys(meta ?? {})) {
        expect(advertised.has(key)).toBe(true);
      }

      // Every advertised command is described; kind agrees with
      // mutation_commands membership.
      for (const cmd of commands) {
        const entry = meta?.[cmd];
        expect(entry, `missing command_metadata for ${cmd}`).toBeDefined();
        expect(entry?.kind).toBe(mutations.has(cmd) ? "mutation" : "read");
      }
      for (const mut of mutations) {
        expect(meta?.[mut]?.kind).toBe("mutation");
      }

      // Mutations are never coalesced; every entry declares a kind.
      for (const [key, entry] of entries) {
        expect(entry.kind === "read" || entry.kind === "mutation").toBe(true);
        if (mutations.has(key)) {
          expect(entry.coalesce).not.toBe(true);
        }
      }
    });
  }
});
