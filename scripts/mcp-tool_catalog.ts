#!/usr/bin/env bun
/**
 * Regenerate `plugins/mcp/tool-catalog.json` from the live `tools/list`
 * surface of `mcp serve` (#297/C2, G4). The catalog is the published,
 * machine-readable tool table; `tests/mcp/conformance.test.ts` fails
 * when it drifts from the server.
 *
 * Usage: bun scripts/mcp-tool_catalog.ts
 */
import { writeFileSync } from "node:fs";
import path from "node:path";
import { pluginBinary } from "../tests/harness/plugin-bin";
import { testEnv } from "../tests/harness/test-env";

const repoRoot = path.join(import.meta.dir, "..");
const outPath = path.join(repoRoot, "plugins", "mcp", "tool-catalog.json");

// `tools/list` is static — a nonexistent socket path is enough; the
// server resolves the target lazily on first socket call.
const socketPath = path.join(repoRoot, ".mcp-catalog-dummy.sock");

const proc = Bun.spawn([pluginBinary("mcp"), "serve", "--socket", socketPath], {
  env: testEnv(),
  stdin: "pipe",
  stdout: "pipe",
  stderr: "pipe",
});
const stdin = proc.stdin as unknown as { write(d: string): void; end(): void };

let buffer = "";
const reader = proc.stdout.getReader();
const decoder = new TextDecoder();
const done = (async () => {
  for (;;) {
    const { done: finished, value } = await reader.read();
    if (finished) break;
    buffer += decoder.decode(value, { stream: true });
    let newline = buffer.indexOf("\n");
    while (newline !== -1) {
      const line = buffer.slice(0, newline).trim();
      buffer = buffer.slice(newline + 1);
      newline = buffer.indexOf("\n");
      if (!line) continue;
      const message = JSON.parse(line) as {
        id?: unknown;
        result?: { tools?: unknown[] };
      };
      if (message.id === "catalog") {
        stdin.end();
        await proc.exited;
        const tools = message.result?.tools ?? [];
        const catalog = {
          contract: "herdr-plugins.mcp/tool-catalog/v1",
          generated_from: "mcp serve tools/list",
          tools,
        };
        writeFileSync(outPath, `${JSON.stringify(catalog, null, 2)}\n`);
        console.log(`wrote ${outPath} (${tools.length} tools)`);
        process.exit(0);
      }
    }
  }
})();

stdin.write(
  `${JSON.stringify({ jsonrpc: "2.0", id: "catalog", method: "tools/list", params: {} })}\n`,
);
await done;
process.exit(1);
