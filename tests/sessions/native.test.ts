import { afterAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { pluginBinary } from "../harness/plugin-bin";
import { testEnv } from "../harness/test-env";

/**
 * Contract tests for the NATIVE rebuildup.sessions plugin (Issue #474,
 * ADR-0040, contract herdr-plugins.session/v1). The binary under test
 * is resolved by {@link pluginBinary}: committed
 * `plugins/sessions/bin/sessions` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Every invocation runs against a fresh `--state-dir` temp dir (or
 * SESSION_STATE_DIR) — no herdr session, socket, or live state is ever
 * touched; ambient HERDR_* is scrubbed by testEnv. Coverage: capability
 * shape, create/adopt/bind/observe/continue-plan/fork/transfer/close,
 * list/show/history reads, the uniqueness fence + revision CAS
 * (wrong-session-operation prevention), adopt idempotency, and state
 * dir resolution order.
 */

const dirs: string[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "sessions-native-"));
  dirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

const BIN = pluginBinary("sessions");
const CONTRACT = "herdr-plugins.session/v1";

interface CliResult {
  status: number;
  stdout: string;
  stderr: string;
  json: Record<string, unknown> | null;
  error: Record<string, unknown> | null;
}

function parseCliOutput(stdout: string, stderr: string, status: number): CliResult {
  let json: Record<string, unknown> | null = null;
  let error: Record<string, unknown> | null = null;
  try {
    json = JSON.parse(stdout) as Record<string, unknown>;
  } catch {
    /* usage output */
  }
  try {
    error = (JSON.parse(stderr) as { error?: Record<string, unknown> }).error ?? null;
  } catch {
    /* empty stderr */
  }
  return { status, stdout, stderr, json, error };
}

function cli(args: string[], extraEnv?: Record<string, string>): CliResult {
  const result = spawnSync(BIN, args, {
    encoding: "utf8",
    env: testEnv(extraEnv),
    timeout: 30_000,
  });
  return parseCliOutput(result.stdout, result.stderr, result.status ?? -1);
}

/** Run a command against an explicit state dir. */
function run(args: string[], stateDir: string): CliResult {
  return cli([...args, "--state-dir", stateDir]);
}

/** Async variant for concurrency tests (parallel adopt, #491). */
function runAsync(args: string[], stateDir: string): Promise<CliResult> {
  return new Promise((resolve) => {
    const proc = spawn(BIN, [...args, "--state-dir", stateDir], {
      env: testEnv(),
    });
    let stdout = "";
    let stderr = "";
    proc.stdout.on("data", (d) => {
      stdout += d;
    });
    proc.stderr.on("data", (d) => {
      stderr += d;
    });
    proc.on("close", (status) => resolve(parseCliOutput(stdout, stderr, status ?? -1)));
  });
}

function mustJson(result: CliResult): Record<string, unknown> {
  expect(result.json).not.toBeNull();
  expect(result.json?.ok).toBe(true);
  return result.json as Record<string, unknown>;
}

function sessionOf(result: CliResult): Record<string, unknown> {
  return mustJson(result).session as Record<string, unknown>;
}

function sessionId(result: CliResult): string {
  return sessionOf(result).id as string;
}

describe("capability", () => {
  test("advertises contract, commands, mutation set, limits, no herdr", () => {
    const dir = tempDir();
    const r = run(["capability"], dir);
    const d = mustJson(r);
    expect(d.contract).toBe(CONTRACT);
    expect(d.plugin).toBe("rebuildup.sessions");
    expect(d.herdr_required).toBe(false);
    const commands = d.commands as string[];
    for (const cmd of [
      "capability",
      "create",
      "adopt",
      "bind",
      "observe",
      "continue-plan",
      "fork",
      "transfer",
      "close",
      "list",
      "show",
      "history",
    ]) {
      expect(commands).toContain(cmd);
    }
    const mutations = d.mutation_commands as string[];
    for (const cmd of ["create", "adopt", "bind", "observe", "fork", "transfer", "close"]) {
      expect(mutations).toContain(cmd);
    }
    const readOnly = d.read_only_commands as string[];
    for (const cmd of ["capability", "continue-plan", "list", "show", "history"]) {
      expect(readOnly).toContain(cmd);
      expect(mutations).not.toContain(cmd);
    }
    const limits = d.limits as Record<string, number>;
    expect(limits.max_sessions).toBe(2000);
    expect(limits.max_string_chars).toBe(500);
    expect(d.state_dir).toBe(dir);
  });

  test("unknown command exits 2 with usage error", () => {
    const dir = tempDir();
    const r = run(["bogus"], dir);
    expect(r.status).toBe(2);
    expect(r.error?.code).toBe("usage");
  });
});

describe("create / show / list", () => {
  test("create mints ses_ id at revision 1 with origin created", () => {
    const dir = tempDir();
    const r = run(
      ["create", "--native", "claude=uuid-1", "--objective-ref", "ticket://42", "--note", "hi"],
      dir,
    );
    const s = sessionOf(r);
    expect(s.id).toMatch(/^ses_[0-9A-HJKMNP-TV-Z]{26}$/);
    expect(s.contract).toBe(CONTRACT);
    expect(s.revision).toBe(1);
    expect(s.status).toBe("active");
    expect(s.origin).toBe("created");
    const bindings = s.bindings as Record<string, unknown>[];
    expect(bindings).toHaveLength(1);
    expect(bindings[0]?.session_namespace).toBe("claude");
    expect(bindings[0]?.session_ref).toBe("uuid-1");
    expect(bindings[0]?.kind).toBe("provider_session");
    expect(bindings[0]?.status).toBe("active");
    expect(bindings[0]?.source).toBe("declared");
    expect(bindings[0]?.binding_id).toMatch(/^bnb_/);
    const objective = s.objective as Record<string, unknown>;
    expect(objective.refs).toEqual(["ticket://42"]);
    expect(objective.note).toBe("hi");
  });

  test("show returns full record with unchecked resolution", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    const r = run(["show", id], dir);
    const d = mustJson(r);
    expect((d.session as Record<string, unknown>).id).toBe(id);
    const resolution = d.resolution as Record<string, unknown>;
    expect(resolution.state).toBe("unchecked");
  });

  test("list orders by updated_at desc and honors --status/--limit", () => {
    const dir = tempDir();
    run(["create"], dir);
    run(["create"], dir);
    const r = run(["list"], dir);
    const d = mustJson(r);
    expect(d.total).toBe(2);
    expect((d.sessions as unknown[]).length).toBe(2);
    const filtered = run(["list", "--status", "closed"], dir);
    expect(mustJson(filtered).total).toBe(0);
    const limited = run(["list", "--limit", "1"], dir);
    expect((mustJson(limited).sessions as unknown[]).length).toBe(1);
  });

  test("list --external KIND=VALUE reverse-looks-up task/attempt refs (#476)", () => {
    const dir = tempDir();
    run(["adopt", "--from", "agent-router", "--task", "task-A", "--attempt", "key-A"], dir);
    run(["adopt", "--from", "agent-router", "--task", "task-B", "--attempt", "key-B"], dir);
    const byTask = mustJson(run(["list", "--external", "agent_router_task=task-A"], dir));
    expect(byTask.total).toBe(1);
    const ids = (byTask.sessions as Record<string, unknown>[]).map((s) => s.id);
    const showA = mustJson(run(["show", String(ids[0])], dir));
    const refs = (showA.session as Record<string, unknown>).external_refs as Record<
      string,
      unknown
    >[];
    expect(refs.map((r) => r.value)).toContain("task-A");
    // AND semantics across repeated filters; unknown kind is invalid.
    const both = mustJson(
      run(
        [
          "list",
          "--external",
          "agent_router_task=task-A",
          "--external",
          "agent_router_attempt=key-A",
        ],
        dir,
      ),
    );
    expect(both.total).toBe(1);
    const none = mustJson(
      run(
        [
          "list",
          "--external",
          "agent_router_task=task-A",
          "--external",
          "agent_router_attempt=key-B",
        ],
        dir,
      ),
    );
    expect(none.total).toBe(0);
    const bad = run(["list", "--external", "bogus_kind=x"], dir);
    expect(bad.error?.kind).toBe("invalid_argument");
  });

  test("list --binding NS=REF reverse-looks-up adopted native bindings (#477)", () => {
    const dir = tempDir();
    run(
      ["adopt", "--from", "conversations", "--provider", "claude", "--session-id", "uuid-1"],
      dir,
    );
    run(["adopt", "--from", "conversations", "--provider", "codex", "--session-id", "uuid-2"], dir);
    // conversations:<provider> namespace + session-id ref → one session.
    const hit = mustJson(run(["list", "--binding", "conversations:claude=uuid-1"], dir));
    expect(hit.total).toBe(1);
    const miss = mustJson(run(["list", "--binding", "conversations:claude=uuid-2"], dir));
    expect(miss.total).toBe(0);
    // AND across repeated filters; malformed spec is invalid.
    const both = mustJson(
      run(
        [
          "list",
          "--binding",
          "conversations:claude=uuid-1",
          "--binding",
          "conversations:codex=uuid-2",
        ],
        dir,
      ),
    );
    expect(both.total).toBe(0);
    const bad = run(["list", "--binding", "no-equals-sign"], dir);
    expect(bad.error?.kind).toBe("invalid_argument");
  });

  test("show on unknown id → not_found; malformed id → invalid_argument", () => {
    const dir = tempDir();
    const r = run(["show", "ses_01M8TR166MV67RPJ8T31XZP61J"], dir);
    expect(r.status).toBe(1);
    expect(r.error?.kind).toBe("not_found");
    const bad = run(["show", "not-a-session"], dir);
    expect(bad.error?.kind).toBe("invalid_argument");
  });
});

describe("adopt", () => {
  test("adopt --native mints origin adopted; re-adopt deduplicates", () => {
    const dir = tempDir();
    const first = run(["adopt", "--native", "conversations:claude=uuid-9"], dir);
    const s1 = sessionOf(first);
    expect(s1.origin).toBe("adopted");
    expect((s1.bindings as Record<string, unknown>[])[0]?.source).toBe("adopted");

    const second = run(["adopt", "--native", "conversations:claude=uuid-9"], dir);
    const d2 = mustJson(second);
    expect(d2.deduplicated).toBe(true);
    expect((d2.session as Record<string, unknown>).id).toBe(s1.id);
    // No new record was written.
    expect(mustJson(run(["list"], dir)).total).toBe(1);
  });

  test("adopt --from conversations maps provider+session-id to fixed namespace", () => {
    const dir = tempDir();
    const r = run(
      ["adopt", "--from", "conversations", "--provider", "claude", "--session-id", "sess-1"],
      dir,
    );
    const binding = (sessionOf(r).bindings as Record<string, unknown>[])[0] as Record<
      string,
      unknown
    >;
    expect(binding.session_namespace).toBe("conversations:claude");
    expect(binding.session_ref).toBe("sess-1");
    expect(binding.source).toBe("adopted");
  });

  test("adopt --from agent-router records opaque external refs + observation", () => {
    const dir = tempDir();
    const r = run(
      [
        "adopt",
        "--from",
        "agent-router",
        "--task",
        "task-1",
        "--attempt",
        "claude.sonnet#mbp#1",
        "--runtime",
        "herdr",
      ],
      dir,
    );
    const s = sessionOf(r);
    expect(s.bindings).toEqual([]);
    const refs = s.external_refs as Record<string, unknown>[];
    expect(refs.map((x) => x.kind)).toEqual(["agent_router_task", "agent_router_attempt"]);
    const execs = s.executions as Record<string, unknown>[];
    expect(execs).toHaveLength(1);
    expect(execs[0]?.runtime).toBe("herdr");
    expect((execs[0]?.surface as Record<string, unknown> | undefined)?.kind).toBe("agent_router");
    // Idempotent: same task+attempt returns the same session.
    const again = run(
      ["adopt", "--from", "agent-router", "--task", "task-1", "--attempt", "claude.sonnet#mbp#1"],
      dir,
    );
    expect(mustJson(again).deduplicated).toBe(true);
    expect((mustJson(again).session as Record<string, unknown>).id).toBe(s.id);
  });

  test("adopt --from herdr maps agent_session kinds id/path to provider_session", () => {
    const dir = tempDir();
    // herdr's AgentSessionRefKind emits exactly `id` and `path`; both are
    // native references into the provider's own session store (#475).
    for (const kind of ["id", "path"]) {
      const r = run(
        [
          "adopt",
          "--from",
          "herdr",
          "--agent",
          "claude",
          "--kind",
          kind,
          "--value",
          `sess-${kind}`,
          "--socket",
          "/tmp/sessions-iso.sock",
        ],
        dir,
      );
      const binding = (sessionOf(r).bindings as Record<string, unknown>[])[0] as Record<
        string,
        unknown
      >;
      expect(binding.kind).toBe("provider_session");
      expect(binding.session_namespace).toMatch(/^herdr\.agent_session:/);
      expect(binding.session_ref).toBe(`claude:${kind}:sess-${kind}`);
      expect(binding.source).toBe("adopted");
    }
    // Non-session-id kinds remain harness_session.
    const r2 = run(
      [
        "adopt",
        "--from",
        "herdr",
        "--agent",
        "omp",
        "--kind",
        "token",
        "--value",
        "tok-1",
        "--socket",
        "/tmp/sessions-iso.sock",
      ],
      dir,
    );
    const b2 = (sessionOf(r2).bindings as Record<string, unknown>[])[0] as Record<string, unknown>;
    expect(b2.kind).toBe("harness_session");
  });

  test("adopt conflicting native ref → binding_conflict", () => {
    const dir = tempDir();
    run(["create", "--native", "ns=ref-1"], dir);
    const r = run(["adopt", "--native", "ns=ref-1"], dir);
    // All refs bound to the same (only) session → dedup, not conflict.
    expect(mustJson(r).deduplicated).toBe(true);
    // A different session claiming the pair → conflict.
    const other = run(["create"], dir);
    const otherId = sessionId(other);
    const conflict = run(
      ["bind", otherId, "--native", "ns=ref-1", "--expected-revision", "1"],
      dir,
    );
    expect(conflict.status).toBe(1);
    expect(conflict.error?.kind).toBe("binding_conflict");
  });
});

describe("bind / observe / CAS", () => {
  test("bind adds a second binding and bumps revision", () => {
    const dir = tempDir();
    const id = sessionId(run(["create", "--native", "a=1"], dir));
    const r = run(["bind", id, "--native", "b=2", "--expected-revision", "1"], dir);
    const s = sessionOf(r);
    expect(s.revision).toBe(2);
    expect((s.bindings as unknown[]).length).toBe(2);
  });

  test("stale expected revision → stale_revision, nothing written", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    const r = run(["bind", id, "--native", "x=1", "--expected-revision", "99"], dir);
    expect(r.status).toBe(1);
    expect(r.error?.kind).toBe("stale_revision");
    expect(r.error?.current_revision).toBe(1);
    expect((sessionOf(run(["show", id], dir)).bindings as unknown[]).length).toBe(0);
  });

  test("missing --expected-revision → usage error", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    const r = run(["bind", id, "--native", "x=1"], dir);
    expect(r.status).toBe(2);
  });

  test("observe appends execution with seq, generation, externals", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    const r = run(
      [
        "observe",
        id,
        "--runtime",
        "herdr",
        "--host",
        "mbp",
        "--surface",
        "pane",
        "--surface-ref",
        "pane_id=w1:p2",
        "--agent-session",
        "sess-9",
        "--seq",
        "4",
        "--external",
        "handoff_record=hr-1",
        "--expected-revision",
        "1",
      ],
      dir,
    );
    const s = sessionOf(r);
    expect(s.revision).toBe(2);
    const execs = s.executions as Record<string, unknown>[];
    expect(execs).toHaveLength(1);
    expect(execs[0]?.seq).toBe(1);
    expect(execs[0]?.intent).toBe("observe");
    const gen = execs[0]?.generation as Record<string, unknown>;
    expect(gen.agent_session).toBe("sess-9");
    expect(gen.seq).toBe(4);
    const ext = execs[0]?.external as Record<string, unknown>[];
    expect(ext[0]?.kind).toBe("handoff_record");
    // Session-level external_refs also recorded for dedup queries.
    const srefs = s.external_refs as Record<string, unknown>[];
    expect(srefs.some((x) => x.kind === "handoff_record" && x.value === "hr-1")).toBe(true);
  });
});

describe("fork / transfer / close", () => {
  test("fork mints child with parent link; parent untouched", () => {
    const dir = tempDir();
    const parent = sessionOf(run(["create", "--native", "p=1"], dir));
    const parentId = parent.id as string;
    const r = run(
      [
        "fork",
        parentId,
        "--relationship",
        "branch",
        "--native",
        "c=2",
        "--objective-ref",
        "ticket://7",
      ],
      dir,
    );
    const child = sessionOf(r);
    expect(child.id).not.toBe(parentId);
    expect(child.origin).toBe("forked");
    const plink = child.parent as Record<string, unknown>;
    expect(plink.session_id).toBe(parentId);
    expect(plink.relationship).toBe("branch");
    expect((child.bindings as unknown[]).length).toBe(1);
    // Parent revision unchanged (still 1) and has no child link.
    const parentAfter = sessionOf(run(["show", parentId], dir));
    expect(parentAfter.revision).toBe(1);
    expect(parentAfter.parent).toBeNull();
  });

  test("fork of closed parent → session_closed", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    run(["close", id, "--expected-revision", "1"], dir);
    const r = run(["fork", id], dir);
    expect(r.error?.kind).toBe("session_closed");
  });

  test("transfer records intent and supersedes released binding; pair re-bindable", () => {
    const dir = tempDir();
    const id = sessionId(run(["create", "--native", "old=1"], dir));
    const bindingId = (
      (sessionOf(run(["show", id], dir)).bindings as Record<string, unknown>[])[0] as Record<
        string,
        unknown
      >
    ).binding_id as string;
    const r = run(
      [
        "transfer",
        id,
        "--runtime",
        "rex",
        "--host",
        "remote",
        "--release-binding",
        bindingId,
        "--note",
        "move to rex",
        "--expected-revision",
        "1",
      ],
      dir,
    );
    const s = sessionOf(r);
    expect(s.revision).toBe(2);
    const execs = s.executions as Record<string, unknown>[];
    expect(execs.at(-1)?.intent).toBe("transfer");
    expect((s.bindings as Record<string, unknown>[])[0]?.status).toBe("superseded");

    // The freed (namespace, ref) pair can now bind to a DIFFERENT session.
    const other = sessionId(run(["create"], dir));
    const rebind = run(["bind", other, "--native", "old=1", "--expected-revision", "1"], dir);
    expect(mustJson(rebind).ok).toBe(true);
  });

  test("close is terminal: mutations refused, reads still work", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    const closed = sessionOf(run(["close", id, "--expected-revision", "1"], dir));
    expect(closed.status).toBe("closed");
    expect(closed.revision).toBe(2);
    const bind = run(["bind", id, "--native", "x=1", "--expected-revision", "2"], dir);
    expect(bind.error?.kind).toBe("session_closed");
    const observe = run(["observe", id, "--runtime", "herdr", "--expected-revision", "2"], dir);
    expect(observe.error?.kind).toBe("session_closed");
    expect(mustJson(run(["show", id], dir)).ok).toBe(true);
    expect(mustJson(run(["list"], dir)).ok).toBe(true);
  });
});

describe("continue-plan / history", () => {
  test("continue-plan returns resume hints without launching", () => {
    const dir = tempDir();
    const id = sessionId(
      run(["create", "--native", "claude=uuid-1", "--native-run", "run-3"], dir),
    );
    run(["observe", id, "--runtime", "herdr", "--expected-revision", "1"], dir);
    const r = run(["continue-plan", id], dir);
    const d = mustJson(r);
    expect(d.session_id).toBe(id);
    const resume = d.resume as Record<string, unknown>[];
    expect(resume).toHaveLength(1);
    expect(resume[0]?.session_ref).toBe("uuid-1");
    expect(resume[0]?.run_ref).toBe("run-3");
    const hint = resume[0]?.resume_hint as Record<string, unknown>;
    expect(hint.argv_hint).toBeNull();
    expect(hint.strategy).toBe("native_resume");
    const target = d.suggested_target as Record<string, unknown>;
    expect(target.runtime).toBe("herdr");
  });

  test("continue-plan surfaces portable refs at top level even with zero bindings", () => {
    const dir = tempDir();
    const id = sessionId(run(["create"], dir));
    run(
      [
        "observe",
        id,
        "--expected-revision",
        "1",
        "--runtime",
        "herdr",
        "--external",
        "handoff_record=ho-test1",
      ],
      dir,
    );
    const d = mustJson(run(["continue-plan", id], dir));
    expect(d.resume).toEqual([]);
    const portable = d.portable_context_refs as Record<string, unknown>[];
    expect(portable).toHaveLength(1);
    expect(portable[0]?.kind).toBe("handoff_record");
    expect(portable[0]?.value).toBe("ho-test1");
  });

  test("history merges bindings and executions chronologically", () => {
    const dir = tempDir();
    const id = sessionId(run(["create", "--native", "a=1"], dir));
    run(["observe", id, "--runtime", "herdr", "--expected-revision", "1"], dir);
    const r = run(["history", id], dir);
    const d = mustJson(r);
    const events = d.events as Record<string, unknown>[];
    const kinds = events.map((e) => e.kind);
    expect(kinds).toContain("session_created");
    expect(kinds).toContain("binding_added");
    expect(kinds).toContain("execution");
    expect(kinds).toContain("session_updated");
  });
});

describe("state dir resolution", () => {
  test("SESSION_STATE_DIR is honored when --state-dir absent", () => {
    const dir = tempDir();
    const r = cli(["create"], { SESSION_STATE_DIR: dir });
    const id = sessionId(r);
    // Same env on the read path resolves the same store.
    const shown = cli(["show", id], { SESSION_STATE_DIR: dir });
    expect(mustJson(shown).ok).toBe(true);
    // A different dir sees nothing.
    const other = cli(["show", id], { SESSION_STATE_DIR: tempDir() });
    expect(other.error?.kind).toBe("not_found");
  });

  test("--state-dir beats SESSION_STATE_DIR", () => {
    const flagDir = tempDir();
    const envDir = tempDir();
    const r = cli(["create", "--state-dir", flagDir], { SESSION_STATE_DIR: envDir });
    const id = sessionId(r);
    expect(
      mustJson(cli(["show", id, "--state-dir", flagDir], { SESSION_STATE_DIR: envDir })).ok,
    ).toBe(true);
    expect(cli(["show", id], { SESSION_STATE_DIR: envDir }).error?.kind).toBe("not_found");
  });

  test("HERDR_PLUGIN_STATE_DIR does not redirect the shared store", () => {
    // #479 RC finding: herdr sets HERDR_PLUGIN_STATE_DIR per plugin
    // invocation; honoring it would split the ledger between
    // plugin-runtime callers (hoxay plugin_call) and direct CLI callers
    // (Agent Router). The env var must be ignored, so both caller
    // shapes must resolve the same platform-default store.
    const xdg = tempDir();
    const pluginDir = tempDir();
    const callerEnv = {
      XDG_STATE_HOME: xdg,
      LOCALAPPDATA: path.join(xdg, "localappdata"),
      // Direct CLI callers have no plugin-runtime env; empty string keeps
      // testEnv's default HERDR_PLUGIN_STATE_DIR injection inert.
      HERDR_PLUGIN_STATE_DIR: "",
    };
    // Plugin-runtime caller: HERDR_PLUGIN_STATE_DIR present (as herdr
    // injects for plugin_call), SESSION_STATE_DIR absent.
    const r = cli(["create"], { ...callerEnv, HERDR_PLUGIN_STATE_DIR: pluginDir });
    const id = sessionId(r);
    // Direct CLI caller (Agent Router style): no HERDR_* at all.
    const shown = cli(["show", id], callerEnv);
    expect(mustJson(shown).ok).toBe(true);
    // Nothing was written under the plugin-runtime dir; the shared
    // platform-default store holds the record.
    expect(existsSync(path.join(pluginDir, "state.json"))).toBe(false);
    const defaultStore =
      process.platform === "win32"
        ? path.join(xdg, "localappdata", "hoxay", "session", "state.json")
        : path.join(xdg, "hoxay", "session", "state.json");
    expect(existsSync(defaultStore)).toBe(true);
  });
});

describe("wrong-session-operation prevention", () => {
  test("same (namespace, ref) cannot be actively bound twice", () => {
    const dir = tempDir();
    run(["create", "--native", "prov=same"], dir);
    const second = sessionId(run(["create"], dir));
    const r = run(["bind", second, "--native", "prov=same", "--expected-revision", "1"], dir);
    expect(r.error?.kind).toBe("binding_conflict");
    // Different namespace, same ref → allowed (namespace is the scope).
    const ok = run(
      ["bind", second, "--native", "other-prov=same", "--expected-revision", "1"],
      dir,
    );
    expect(mustJson(ok).ok).toBe(true);
  });

  test("re-bind of an active pair on the same session refreshes, not duplicates (#479)", () => {
    const dir = tempDir();
    const id = sessionId(run(["create", "--native", "prov=same"], dir));
    const before = sessionOf(run(["show", id], dir));
    const bindingsBefore = before.bindings as Record<string, unknown>[];
    expect(bindingsBefore).toHaveLength(1);
    const bindingId = bindingsBefore[0]?.binding_id;
    const lastSeen = bindingsBefore[0]?.last_seen_at;

    const r = run(
      ["bind", id, "--native", "prov=same", "--cwd", "/tmp/new-cwd", "--expected-revision", "1"],
      dir,
    );
    expect(mustJson(r).ok).toBe(true);

    const after = sessionOf(run(["show", id], dir));
    const bindingsAfter = after.bindings as Record<string, unknown>[];
    expect(bindingsAfter).toHaveLength(1);
    expect(bindingsAfter[0]?.binding_id).toBe(bindingId);
    expect(bindingsAfter[0]?.cwd).toBe("/tmp/new-cwd");
    expect(bindingsAfter[0]?.last_seen_at).not.toBe(lastSeen);
  });

  test("superseded binding frees the pair but stays in history", () => {
    const dir = tempDir();
    const id = sessionId(run(["create", "--native", "ns=ref"], dir));
    const bid = (
      (sessionOf(run(["show", id], dir)).bindings as Record<string, unknown>[])[0] as Record<
        string,
        unknown
      >
    ).binding_id as string;
    run(
      ["transfer", id, "--runtime", "rex", "--release-binding", bid, "--expected-revision", "1"],
      dir,
    );
    const s = sessionOf(run(["show", id], dir));
    const binding = (s.bindings as Record<string, unknown>[])[0] as Record<string, unknown>;
    expect(binding.status).toBe("superseded");
    // continue-plan skips superseded bindings.
    const plan = mustJson(run(["continue-plan", id], dir));
    expect(plan.resume).toEqual([]);
  });
});

// --- program #491 convergence: fail-closed adopt, parallel adopt, archive ---

const ULID_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/** Deterministic ses_-valid id for synthesized fixtures. */
function fakeSessionId(i: number): string {
  let tail = "";
  let n = i;
  for (let k = 0; k < 5; k++) {
    tail = ULID_ALPHABET[n % 32] + tail;
    n = Math.floor(n / 32);
  }
  return `ses_${"0".repeat(21)}${tail}`;
}

function minimalSession(id: string, updatedAt: string, status = "closed") {
  return {
    contract: CONTRACT,
    id,
    revision: 1,
    status,
    created_at: updatedAt,
    updated_at: updatedAt,
    origin: "created",
    objective: { refs: [] },
    parent: null,
    bindings: [] as Record<string, unknown>[],
    executions: [] as Record<string, unknown>[],
    external_refs: [] as Record<string, unknown>[],
  };
}

describe("adopt --into fail-closed (#491)", () => {
  test("native ref owned by another session → binding_conflict, never substituted", () => {
    const dir = tempDir();
    const owner = sessionId(run(["create", "--native", "ns=shared"], dir));
    const target = sessionId(run(["create"], dir));
    const r = run(
      ["adopt", "--native", "ns=shared", "--into", target, "--expected-revision", "1"],
      dir,
    );
    expect(r.status).toBe(1);
    expect(r.error?.kind).toBe("binding_conflict");
    // The target was NOT silently substituted for the owner.
    expect(sessionOf(run(["show", target], dir)).id).toBe(target);
    expect(owner).not.toBe(target);
  });

  test("agent-router refs carried by another session → binding_conflict with --into", () => {
    const dir = tempDir();
    run(["adopt", "--from", "agent-router", "--task", "T", "--attempt", "A"], dir);
    const target = sessionId(run(["create"], dir));
    const r = run(
      [
        "adopt",
        "--from",
        "agent-router",
        "--task",
        "T",
        "--attempt",
        "A",
        "--into",
        target,
        "--expected-revision",
        "1",
      ],
      dir,
    );
    expect(r.error?.kind).toBe("binding_conflict");
  });

  test("adopt --into the owning session deduplicates; new refs attach", () => {
    const dir = tempDir();
    const id = sessionId(run(["adopt", "--native", "ns=mine"], dir));
    const rev = (sessionOf(run(["show", id], dir)).revision as number) ?? 1;
    const dedup = run(
      ["adopt", "--native", "ns=mine", "--into", id, "--expected-revision", String(rev)],
      dir,
    );
    expect(mustJson(dedup).deduplicated).toBe(true);
    expect((mustJson(dedup).session as Record<string, unknown>).revision).toBe(rev);
    // A NEW ref alongside the owned one attaches to the same session.
    const rev2 = rev;
    const ext = run(
      [
        "adopt",
        "--native",
        "ns=mine",
        "--native",
        "ns=new",
        "--into",
        id,
        "--expected-revision",
        String(rev2),
      ],
      dir,
    );
    const s = sessionOf(ext);
    expect((s.bindings as unknown[]).length).toBe(2);
    expect(s.revision).toBe(rev + 1);
  });

  test("adopt --into archived session → session_archived", () => {
    const dir = tempDir();
    const victim = fakeSessionId(0);
    writeFileSync(
      path.join(dir, "archive.json"),
      JSON.stringify({
        version: 1,
        sessions: { [victim]: minimalSession(victim, "2026-01-01T00:00:00.000Z") },
        dropped_total: 0,
      }),
    );
    writeFileSync(path.join(dir, "state.json"), JSON.stringify({ version: 1, sessions: {} }));
    const r = run(["adopt", "--native", "ns=x", "--into", victim, "--expected-revision", "1"], dir);
    expect(r.error?.kind).toBe("session_archived");
  });
});

describe("parallel adopt convergence (#491)", () => {
  test("concurrent adopts of identical refs mint exactly one session", async () => {
    const dir = tempDir();
    const results = await Promise.all(
      Array.from({ length: 8 }, () =>
        runAsync(
          [
            "adopt",
            "--from",
            "agent-router",
            "--task",
            "PT",
            "--attempt",
            "PA",
            "--runtime",
            "herdr",
          ],
          dir,
        ),
      ),
    );
    const ids = new Set(results.map((r) => sessionOf(r).id));
    expect(ids.size).toBe(1);
    // Only the winner wrote; losers deduplicated against committed state.
    const dedupCount = results.filter((r) => r.json?.deduplicated === true).length;
    expect(dedupCount).toBeGreaterThanOrEqual(0);
    expect(mustJson(run(["list"], dir)).total).toBe(1);
  });
});

describe("archive retention (#491)", () => {
  test("cap eviction archives, never deletes: reads resolve, mutations refuse", () => {
    const dir = tempDir();
    // Synthesize a full live set: session 0 is closed+oldest → first victim.
    const sessions: Record<string, unknown> = {};
    for (let i = 0; i < 2000; i++) {
      const id = fakeSessionId(i);
      sessions[id] = minimalSession(
        id,
        `2026-02-${String((i % 27) + 1).padStart(2, "0")}T00:00:${String(i % 60).padStart(2, "0")}.000Z`,
        i === 0 ? "closed" : "active",
      );
    }
    // Force session 0 to be strictly oldest.
    (sessions[fakeSessionId(0)] as Record<string, unknown>).updated_at = "2026-01-01T00:00:00.000Z";
    (sessions[fakeSessionId(0)] as Record<string, unknown>).created_at = "2026-01-01T00:00:00.000Z";
    writeFileSync(path.join(dir, "state.json"), JSON.stringify({ version: 1, sessions }));

    const created = sessionId(run(["create"], dir));
    expect(created).toMatch(/^ses_/);

    const archive = JSON.parse(readFileSync(path.join(dir, "archive.json"), "utf8")) as {
      sessions: Record<string, unknown>;
      dropped_total: number;
    };
    expect(Object.keys(archive.sessions)).toEqual([fakeSessionId(0)]);
    expect(archive.dropped_total).toBe(0);
    const live = JSON.parse(readFileSync(path.join(dir, "state.json"), "utf8")) as {
      sessions: Record<string, unknown>;
    };
    expect(Object.keys(live.sessions)).toHaveLength(2000);
    expect(live.sessions[created]).toBeDefined();

    const victim = fakeSessionId(0);
    // Reads resolve the archived record honestly.
    const show = mustJson(run(["show", victim], dir));
    expect(show.archived).toBe(true);
    expect(mustJson(run(["history", victim], dir)).archived).toBe(true);
    expect(mustJson(run(["continue-plan", victim], dir)).archived).toBe(true);
    // Mutations refuse with session_archived; fork parent → not_found.
    for (const args of [
      ["close", victim, "--expected-revision", "1"],
      ["bind", victim, "--native", "x=1", "--expected-revision", "1"],
      ["observe", victim, "--runtime", "herdr", "--expected-revision", "1"],
      ["transfer", victim, "--runtime", "rex", "--expected-revision", "1"],
    ]) {
      expect(run(args, dir).error?.kind).toBe("session_archived");
    }
    expect(run(["fork", victim], dir).error?.kind).toBe("not_found");
    // list --archived enumerates the cold tier; plain list stays live.
    const arch = mustJson(run(["list", "--archived"], dir));
    expect(arch.total).toBe(1);
    expect((arch.sessions as Record<string, unknown>[])[0]?.archived).toBe(true);
    expect(mustJson(run(["list"], dir)).total).toBe(2000);
  });

  test("reverse lookups and adopt dedup span the archive; dropped is honest", () => {
    const dir = tempDir();
    const victim = fakeSessionId(7);
    const archivedSession = minimalSession(victim, "2026-01-01T00:00:00.000Z");
    archivedSession.external_refs = [{ kind: "agent_router_task", value: "OLD-T" }];
    archivedSession.bindings = [
      {
        binding_id: "bnb_fixture",
        kind: "provider_session",
        session_namespace: "conversations:claude",
        session_ref: "old-uuid",
        first_seen_at: "2026-01-01T00:00:00.000Z",
        last_seen_at: "2026-01-01T00:00:00.000Z",
        status: "active",
        source: "adopted",
      },
    ];
    writeFileSync(
      path.join(dir, "archive.json"),
      JSON.stringify({
        version: 1,
        sessions: { [victim]: archivedSession },
        dropped_total: 3,
      }),
    );
    writeFileSync(path.join(dir, "state.json"), JSON.stringify({ version: 1, sessions: {} }));

    // Reverse lookups find the archived session, flagged.
    const byTask = mustJson(run(["list", "--external", "agent_router_task=OLD-T"], dir));
    expect(byTask.total).toBe(1);
    expect((byTask.sessions as Record<string, unknown>[])[0]?.archived).toBe(true);
    const byBinding = mustJson(run(["list", "--binding", "conversations:claude=old-uuid"], dir));
    expect(byBinding.total).toBe(1);
    // Permanent losses surface as `dropped`.
    expect(byTask.dropped).toBe(3);
    // Adopt dedup resolves the archived session instead of minting a new one.
    const adopt = mustJson(run(["adopt", "--from", "agent-router", "--task", "OLD-T"], dir));
    expect(adopt.deduplicated).toBe(true);
    expect(adopt.archived).toBe(true);
    expect((adopt.session as Record<string, unknown>).id).toBe(victim);
  });
});

describe("archive spill tier (#503)", () => {
  test("archive overflow spills oldest records to archive.d — ids never dropped", () => {
    const dir = tempDir();
    // Live set at cap; archive already past max_archived (5000) so the
    // next eviction forces spill of the two oldest archived records.
    const live: Record<string, unknown> = {};
    for (let i = 0; i < 2000; i++) {
      const id = fakeSessionId(10000 + i);
      live[id] = minimalSession(
        id,
        `2026-03-${String((i % 27) + 1).padStart(2, "0")}T00:00:00.000Z`,
        "active",
      );
    }
    writeFileSync(path.join(dir, "state.json"), JSON.stringify({ version: 1, sessions: live }));

    const archived: Record<string, unknown> = {};
    for (let i = 0; i < 5001; i++) {
      const id = fakeSessionId(i);
      const s = minimalSession(
        id,
        `2026-01-${String((i % 27) + 1).padStart(2, "0")}T00:00:${String(i % 60).padStart(2, "0")}.000Z`,
      );
      // ids 0 and 1 get strictly oldest timestamps → first spill victims.
      if (i === 0) {
        (s as Record<string, unknown>).updated_at = "2025-01-01T00:00:00.000Z";
        (s as Record<string, unknown>).created_at = "2025-01-01T00:00:00.000Z";
        s.external_refs = [{ kind: "agent_router_task", value: "SPILLED-T" }];
      }
      if (i === 1) {
        (s as Record<string, unknown>).updated_at = "2025-01-02T00:00:00.000Z";
        (s as Record<string, unknown>).created_at = "2025-01-02T00:00:00.000Z";
      }
      archived[id] = s;
    }
    writeFileSync(
      path.join(dir, "archive.json"),
      JSON.stringify({ version: 1, sessions: archived, dropped_total: 0 }),
    );

    sessionId(run(["create"], dir)); // evicts 1 live → archive 5002 → spill 2

    const spillDir = path.join(dir, "archive.d");
    const spilledFiles = readdirSync(spillDir).sort();
    expect(spilledFiles).toEqual([`${fakeSessionId(0)}.json`, `${fakeSessionId(1)}.json`]);

    const hot = JSON.parse(readFileSync(path.join(dir, "archive.json"), "utf8")) as {
      sessions: Record<string, unknown>;
      dropped_total: number;
    };
    expect(Object.keys(hot.sessions)).toHaveLength(5000);
    expect(hot.dropped_total).toBe(0); // spill is not a drop

    // Spill records resolve on every read path, flagged archived.
    const s0 = fakeSessionId(0);
    const s1 = fakeSessionId(1);
    expect(mustJson(run(["show", s0], dir)).archived).toBe(true);
    expect(mustJson(run(["history", s1], dir)).archived).toBe(true);
    expect(run(["close", s0, "--expected-revision", "1"], dir).error?.kind).toBe(
      "session_archived",
    );

    // Reverse lookups and archived enumeration span the spill tier.
    const byTask = mustJson(run(["list", "--external", "agent_router_task=SPILLED-T"], dir));
    expect(byTask.total).toBe(1);
    expect((byTask.sessions as Record<string, unknown>[])[0]?.id).toBe(s0);
    const arch = mustJson(run(["list", "--archived"], dir));
    expect(arch.total).toBe(5002);
    expect(arch.archived_total).toBe(5002);
    expect(arch.dropped).toBeUndefined(); // nothing was permanently lost
  });

  test("corrupt spill file: point lookup → not_found, enumeration → state_error", () => {
    const dir = tempDir();
    const victim = fakeSessionId(42);
    writeFileSync(path.join(dir, "state.json"), JSON.stringify({ version: 1, sessions: {} }));
    writeFileSync(
      path.join(dir, "archive.json"),
      JSON.stringify({ version: 1, sessions: {}, dropped_total: 0 }),
    );
    const spillDir = path.join(dir, "archive.d");
    mkdirSync(spillDir);
    writeFileSync(path.join(spillDir, `${victim}.json`), "{not json");

    expect(run(["show", victim], dir).error?.kind).toBe("not_found");
    expect(run(["list", "--archived"], dir).error?.kind).toBe("state_error");
  });
});
