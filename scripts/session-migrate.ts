#!/usr/bin/env bun
/**
 * session-migrate.ts — bulk `adopt` driver for existing histories
 * (Issue #475, contract herdr-plugins.session/v1, ADR-0040).
 *
 * Reads the Agent Router task store and the conversations plugin index
 * READ-ONLY and emits/runs `sessions adopt` invocations so existing
 * identities become logical Sessions without rewriting any source
 * data. Re-running is safe: adopt deduplicates already-bound refs.
 *
 * Sources:
 *   agent-router   ~/.local/state/agent/tasks/*.json (AGENT_STATE_DIR /
 *                  XDG_STATE_HOME aware, same resolution as
 *                  dotfiles script/agent/contract.ts agentStateDir)
 *   conversations  <conversations plugin state>/state.json `sessions`
 *                  map (`<provider>:<session-id>` index keys)
 *
 * herdr `agent_session` values are NOT bulk-migrated here: they live
 * in a running herdr session and are adopted per session via
 * `sessions adopt --from herdr --agent A --kind K --value V`
 * (see docs/research/sessions/adopt-migration-verification.md).
 *
 * Usage:
 *   bun scripts/session-migrate.ts                 # dry-run: print plan
 *   bun scripts/session-migrate.ts --apply         # execute adopts
 *   bun scripts/session-migrate.ts --source agent-router --apply
 *   bun scripts/session-migrate.ts --source conversations --apply
 *
 * Options:
 *   --source NAME        agent-router | conversations (repeatable;
 *                        default: both)
 *   --apply              execute; without it only the plan is printed
 *   --task-dir DIR       Agent Router task state dir
 *   --conversations-state FILE  conversations plugin state.json
 *   --sessions-bin PATH  sessions binary (default: committed launcher)
 *   --state-dir DIR      sessions --state-dir (forwarded to every call)
 *
 * Output: one JSON line per record on stdout
 *   {"source","key","command"|"session_id","deduplicated","ok",...}
 * Summary counts go to stderr.
 */

import { spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";

const REPO_ROOT = path.join(import.meta.dir, "..");

interface Options {
  apply: boolean;
  sources: Set<string>;
  taskDir?: string;
  conversationsState?: string;
  sessionsBin: string;
  stateDir?: string;
}

function parseArgs(argv: string[]): Options {
  const opts: Options = {
    apply: false,
    sources: new Set(),
    sessionsBin: path.join(REPO_ROOT, "plugins", "sessions", "bin", "sessions"),
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      const v = argv[++i];
      if (v === undefined) throw new Error(`missing value for ${a}`);
      return v;
    };
    if (a === "--help" || a === "-h") {
      console.log(
        "usage: bun scripts/session-migrate.ts [--apply] [--source agent-router|conversations]... " +
          "[--task-dir DIR] [--conversations-state FILE] [--sessions-bin PATH] [--state-dir DIR]",
      );
      process.exit(0);
    }
    switch (a) {
      case "--apply":
        opts.apply = true;
        break;
      case "--source": {
        const s = next();
        if (s !== "agent-router" && s !== "conversations") {
          throw new Error(`unknown --source ${s}`);
        }
        opts.sources.add(s);
        break;
      }
      case "--task-dir":
        opts.taskDir = next();
        break;
      case "--conversations-state":
        opts.conversationsState = next();
        break;
      case "--sessions-bin":
        opts.sessionsBin = next();
        break;
      case "--state-dir":
        opts.stateDir = next();
        break;
      default:
        throw new Error(`unknown argument ${a}`);
    }
  }
  if (opts.sources.size === 0) {
    opts.sources.add("agent-router");
    opts.sources.add("conversations");
  }
  return opts;
}

function agentStateDir(): string {
  const override = process.env.AGENT_STATE_DIR;
  if (override) return override;
  const stateHome = process.env.XDG_STATE_HOME || path.join(homedir(), ".local", "state");
  return path.join(stateHome, "agent");
}

function defaultConversationsState(): string {
  const pluginRoot =
    process.env.HERDR_PLUGIN_STATE_DIR ??
    path.join(homedir(), ".local", "state", "herdr", "plugins");
  return path.join(pluginRoot, "rebuildup.conversations", "state.json");
}

interface PlannedAdopt {
  source: string;
  key: string;
  args: string[];
}

interface PlanResult {
  plans: PlannedAdopt[];
  skipped: string[];
}

function planAgentRouter(taskDir: string): PlanResult {
  const skipped: string[] = [];
  if (!existsSync(taskDir)) return { plans: [], skipped };
  const plans: PlannedAdopt[] = [];
  for (const file of readdirSync(taskDir).sort()) {
    if (!file.endsWith(".json")) continue;
    let record: Record<string, unknown>;
    try {
      record = JSON.parse(readFileSync(path.join(taskDir, file), "utf8"));
    } catch {
      skipped.push(file);
      continue; // unreadable records are skipped, never fabricated
    }
    const descriptor = (record.descriptor ?? {}) as Record<string, unknown>;
    const taskId = descriptor.id;
    const route = descriptor.route;
    const model = descriptor.model;
    if (typeof taskId !== "string" || typeof route !== "string" || typeof model !== "string") {
      skipped.push(file);
      continue;
    }
    // Canonical fencing/journal attempt identity (dotfiles task.ts
    // taskAttemptKey): route#model#<machine="">#taskId — the empty
    // machine segment yields a double '##'. Stored opaque; never parsed.
    const attemptKey = `${route}#${model}##${taskId}`;
    const attempts = [
      ...(Array.isArray(record.history) ? (record.history as Record<string, unknown>[]) : []),
      ...(record.currentAttempt ? [record.currentAttempt as Record<string, unknown>] : []),
    ];
    const runtime =
      (attempts.map((a) => a.runtime).find((r) => typeof r === "string") as string | undefined) ??
      (typeof descriptor.runtime === "string" ? descriptor.runtime : undefined) ??
      "herdr"; // absent runtime = herdr (ADR-0021 backward compat)
    const args = [
      "adopt",
      "--from",
      "agent-router",
      "--task",
      taskId,
      "--attempt",
      attemptKey,
      "--runtime",
      runtime,
      "--route",
      route,
      "--note",
      `agent-router task ${taskId} (route ${route})`,
    ];
    if (typeof descriptor.cwd === "string" && descriptor.cwd.length > 0) {
      args.push("--cwd", descriptor.cwd);
    }
    plans.push({ source: "agent-router", key: taskId, args });
  }
  return { plans, skipped };
}

function planConversations(stateFile: string): PlanResult {
  const skipped: string[] = [];
  if (!existsSync(stateFile)) return { plans: [], skipped };
  let state: Record<string, unknown>;
  try {
    state = JSON.parse(readFileSync(stateFile, "utf8"));
  } catch {
    skipped.push(stateFile);
    return { plans: [], skipped };
  }
  const sessions = (state.sessions ?? {}) as Record<string, unknown>;
  const plans: PlannedAdopt[] = [];
  for (const [indexKey, entry] of Object.entries(sessions)) {
    const e = entry as Record<string, unknown>;
    const provider = e.provider;
    const sessionId = e.session_id;
    if (typeof provider !== "string" || typeof sessionId !== "string") {
      skipped.push(indexKey);
      continue;
    }
    const args = [
      "adopt",
      "--from",
      "conversations",
      "--provider",
      provider,
      "--session-id",
      sessionId,
      "--note",
      `conversations index ${provider}:${sessionId}`,
    ];
    if (typeof e.cwd === "string" && e.cwd.length > 0) {
      args.push("--cwd", e.cwd);
    }
    plans.push({ source: "conversations", key: `${provider}:${sessionId}`, args });
  }
  return { plans, skipped };
}

function main(): number {
  const opts = parseArgs(process.argv.slice(2));
  const plans: PlannedAdopt[] = [];
  const skipped: string[] = [];
  if (opts.sources.has("agent-router")) {
    const r = planAgentRouter(opts.taskDir ?? path.join(agentStateDir(), "tasks"));
    plans.push(...r.plans);
    skipped.push(...r.skipped.map((s) => `agent-router:${s}`));
  }
  if (opts.sources.has("conversations")) {
    const r = planConversations(opts.conversationsState ?? defaultConversationsState());
    plans.push(...r.plans);
    skipped.push(...r.skipped.map((s) => `conversations:${s}`));
  }
  if (skipped.length > 0) {
    console.error(
      `skipped ${skipped.length} unreadable/incomplete record(s): ${skipped.join(", ")}`,
    );
  }

  let ok = 0;
  let deduplicated = 0;
  let failed = 0;
  for (const plan of plans) {
    const args = [...plan.args];
    if (opts.stateDir) args.push("--state-dir", opts.stateDir);
    if (!opts.apply) {
      console.log(
        JSON.stringify({
          source: plan.source,
          key: plan.key,
          dry_run: true,
          command: [opts.sessionsBin, ...args].join(" "),
        }),
      );
      continue;
    }
    const proc = spawnSync(opts.sessionsBin, args, { encoding: "utf8", timeout: 30_000 });
    let doc: Record<string, unknown> | null = null;
    try {
      doc = JSON.parse(proc.stdout) as Record<string, unknown>;
    } catch {
      /* non-JSON output */
    }
    const session = (doc?.session ?? null) as Record<string, unknown> | null;
    const record = {
      source: plan.source,
      key: plan.key,
      ok: proc.status === 0 && doc?.ok === true,
      session_id: session?.id ?? null,
      deduplicated: doc?.deduplicated === true,
      error: doc?.error ?? (proc.status === 0 ? null : proc.stderr?.slice(0, 300)),
    };
    console.log(JSON.stringify(record));
    if (record.ok) {
      ok++;
      if (record.deduplicated) deduplicated++;
    } else {
      failed++;
    }
  }
  console.error(
    `${opts.apply ? "applied" : "planned"}: ${plans.length} adopt(s)` +
      (opts.apply ? `, ok=${ok} deduplicated=${deduplicated} failed=${failed}` : ""),
  );
  return opts.apply && failed > 0 ? 1 : 0;
}

process.exit(main());
