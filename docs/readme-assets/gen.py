#!/usr/bin/env python3
"""Generate the narrow-legible model-diagram SVGs for the README visual
contract (readme-visual-v1): primary message, operations and essential
relationships must stay readable at ~375px without zoom, so every primary
figure uses a ~440px-wide vertical layout with >=11.5px type.

Specs are declarative; run `python3 docs/readme-assets/gen.py` to rewrite
all SVGs. Deterministic: same spec -> same bytes.
"""
import html
from pathlib import Path

ROOT = Path(__file__).resolve().parent
W = 380
MX = 28
BW = W - 2 * MX

C = {
    "bg": "#0d1117", "panel": "#161b22", "edge": "#30363d",
    "txt": "#e6edf3", "dim": "#8b949e", "faint": "#6e7681",
    "green": "#3fb950", "blue": "#58a6ff", "yellow": "#d29922",
    "red": "#f85149", "purple": "#bc8cff", "pink": "#f778ba",
}

# element: ("h", label, color) section header
#          ("n", title, [(text, tone)...], color) full-width node
#          ("pair", (title, lines, color), (title, lines, color)) two nodes
#          ("strip", [(text, tone)...], color) footer strip
# tones: "" normal, "dim", "faint", "acc" (accent-colored)

SPECS = {}


def spec(slug, title, sub, blocks, desc):
    SPECS[slug] = dict(title=title, sub=sub, blocks=blocks, desc=desc)


def n(title, lines, color="#8b949e", acc=None):
    return ("n", title, lines, acc or color)


def pair(a, b):
    return ("pair", a, b)


def node(title, lines, color="#8b949e", acc=None):
    return (title, lines, acc or color)


# ---------------------------------------------------------------- root
spec("root/overview",
     "hoxay-plugins — plugins grouped by the question they answer",
     "fifteen installable plugins · one versioned contract each · herdr keeps sole authority",
     [
         ("h", "SEE what happened", C["green"]),
         pair(node("conversations · usage · sessions", [
             "transcripts → searchable events", "token/quota/cost sums", "durable ses_ ids"], C["green"]),
             node("the question", [
                 "what did the agents do,", "what did it cost, and", "which work is still alive?"], "#8b949e")),
         ("h", "ACT on panes & repos", C["blue"]),
         pair(node("controls · git · inbox · handoff", [
             "guarded agent ops", "repo + forge changes", "organize · transfer"], C["blue"]),
             node("the question", [
                 "drive panes safely and", "change repos without", "losing work or context?"], "#8b949e")),
         ("h", "GENERATE & SCHEDULE", C["yellow"]),
         pair(node("textgen · automations", [
             "validated candidate text", "clock/hook-fired runs"], C["yellow"]),
             node("the question", [
                 "produce text and run", "agents on a schedule", "without a daemon?"], "#8b949e")),
         ("h", "REACH beyond", C["pink"]),
         pair(node("machines · secrets · mcp · artifacts", [
             "fleet inventory", "credential injection", "outside-agent access", "file delivery"], C["pink"]),
             node("the question", [
                 "work across machines,", "credentials, and agents", "herdr did not start?"], "#8b949e")),
         ("strip", [
             ("herdr stays sole authority — PTYs · workspaces · panes · agents · worktrees",
              "acc"),
             ("plugins own only feature state + operations · install independently", "dim"),
         ], "#e6edf3"),
     ],
     "One installable plugin per capability herdr core does not cover, grouped by the daily question each answers. Every plugin speaks one versioned contract and installs on its own.")

# ---------------------------------------------------------------- sessions
spec("sessions/continue-across-harnesses",
     "Continuing the same work across harnesses",
     "one durable ses_ id survives a harness, worker, or machine change",
     [
         ("h", "BEFORE — context trapped in one harness session", C["red"]),
         n("omp-sess-9f2c1d4e7a", [
             "decisions · files · progress live inside", "the native session — harness switch or", "worker replacement loses the thread",
         ], "#8b949e"),
         n("claude starts fresh", [
             "the same task must be re-explained; each", "harness session is a different world",
         ], C["red"]),
         ("h", "AFTER — ses_ id + replaceable bindings", C["green"]),
         n("ses_01M8WT1M… — minted once, never reused", [
             "bindings: omp = omp-sess-… · claude = 4f8a…", "added on observed resume; parent forks stay linked",
         ], C["green"]),
         pair(node("continue", ["same harness →", "native_resume"], C["green"]),
              node("transfer", ["other harness →", "portable_context"], C["blue"])),
         ("strip", [
             ("the Router / handoff / GUI / you all reference the same ses_ id", "acc"),
             ("sessions records identity — it never launches or verifies liveness", "dim"),
         ], "#e6edf3"),
     ],
     "Before: without a shared session id, a task's context lives inside one harness-native session and is lost when that harness is replaced. After: rebuildup.sessions mints one durable ses_ id; native harness sessions become replaceable bindings, so the same work continues via native resume or portable-context transfer.")

spec("sessions/session-anatomy",
     "What a logical session id actually holds",
     "a durable envelope — pointers and observations, never payloads",
     [
         n("ses_01M8WT1M… — logical session", [
             "minted once · never reused · status + revision",
         ], "#e6edf3"),
         ("h", "NATIVE BINDINGS — how to resume each harness", C["green"]),
         n("omp = omp-sess-… · claude = 4f8a…", [
             "kind · namespace · ref · status per harness",
         ], C["green"]),
         ("h", "EXECUTION OBSERVATIONS — what ran, where", C["blue"]),
         n("append-only log", [
             "#1 observe · herdr · omp.groq", "#2 observe · herdr · claude · transfer",
             "runtime · host · surface · route · generation",
         ], C["blue"]),
         ("h", "EXTERNAL REFS — pointers only", C["yellow"]),
         n("agent_router_task · handoff_record · conversation_session", [
             "sessions records the link; the owning plugin keeps the data",
         ], C["yellow"]),
         ("h", "LINEAGE — forks branch, parents untouched", C["purple"]),
         n("parent → child via sessions fork", [
             "origin: adopted · created · forked — `sessions history`",
         ], C["purple"]),
         ("strip", [
             ("cap 2000 live → archived records still resolve (archived: true)", "acc"),
             ("every mutation requires --expected-revision (compare-and-swap)", "dim"),
         ], "#8b949e"),
     ],
     "A ses_ id is a durable envelope: native bindings record how to resume each harness, execution observations append runtime/route/surface history, external refs are pointers to Router tasks, handoff records and conversations, and lineage links forks to parents. Archived records still resolve; mutations require the current revision.")

spec("sessions/lifecycle",
     "Logical session lifecycle — dispatch to close",
     "three events that are easy to conflate stay distinct",
     [
         n("dispatch — agent task run", [
             "Router adopts the task → mints ses_ once",
         ], C["blue"]),
         n("active — bind + observe", [
             "bindings and execution observations accumulate;",
             "continue-plan gives advisory resume hints",
         ], C["green"]),
         pair(node("transfer", ["handoff payload as", "external ref → new", "harness binding"], C["yellow"]),
              node("settle", ["handoff delivery", "verdict:", "delivered | failed"], C["yellow"])),
         n("close — session_closed", [
             "ends the identity lifecycle; reads still resolve",
         ], C["red"]),
         ("strip", [
             ("model turn ends ≠ settle ≠ close — only close emits session_closed", "acc"),
             ("same ses_ id across the whole chain; new harness = new binding", "dim"),
         ], "#8b949e"),
     ],
     "A ses_ id is minted when the Agent Router adopts a task at dispatch. While active, bindings and execution observations accumulate. continue-plan produces advisory resume hints; a portable-context transfer rejoins the same ses_ id on another harness. Handoff settle records a delivery verdict, and close ends the identity lifecycle — three distinct events that are easy to conflate.")

# ---------------------------------------------------------------- inbox
spec("inbox/organize",
     "Organize agent panes without losing them",
     "user-side UI state — execution is never touched",
     [
         ("h", "EVERY AGENT PANE joins the same list", C["blue"]),
         n("w1:p1 claude · w1:p2 codex(blocked) · w2:p1 omp · w2:p2 devin", [
             "identity always carries host/session/workspace/pane",
         ], C["blue"]),
         ("h", "YOU DECIDE — organize marks", C["yellow"]),
         pair(node("settle · snooze · archive", [
             "hide from inbox view", "until wake condition"], C["yellow"]),
              node("pin · order · restore", [
                  "rank · unhide ·", "clear all marks"], C["yellow"])),
         ("h", "THE RESULT — two zones, nothing lost", C["green"]),
         pair(node("inbox — visible", [
             "unorganized panes", "w1:p2 blocked — attention", "is never hidden", "w1:p1 woke — it progressed"], C["green"]),
              node("organized — out of view", [
                  "w2:p1 snoozed → 17:30", "w2:p2 archived — still", "running, never closed"], C["dim"])),
         ("strip", [
             ("settled wakes on state_change_seq / new agent_session · snoozed wakes at --until or early on same signals", "acc"),
             ("archived returns on attention / unarchive — panes are never closed or stopped", "dim"),
         ], "#8b949e"),
     ],
     "Every agent pane can be settled, snoozed, archived, pinned or manually ordered. Organized panes leave the inbox view but are never closed or stopped; attention states like blocked are never hidden. Settled panes wake when their state_change_seq advances or agent session changes, snoozed panes wake at their deadline or early on the same signals, archived panes return on attention or unarchive.")

# ---------------------------------------------------------------- git
spec("git/lanes",
     "Repo truth for agent panes — three guarded lanes",
     "reads never fabricate · mutations are allow-listed · forge writes verify the head",
     [
         n("one pane → its repository", [
             "resolves <pane_id> via herdr; echoes host/session/pane",
             "identity + agent_session + state_change_seq",
         ], "#e6edf3"),
         ("h", "READ — structured, byte-capped, never fabricated", C["green"]),
         n("status · files · diff · compare · log · project · remote", [
             "plus pane tokens: git_branch · git_changes · git_ahead_behind",
         ], C["green"]),
         ("h", "LOCAL MUTATIONS — allow-listed git ops only", C["yellow"]),
         n("stage · unstage · commit · branch · upstream · fetch · push", [
             "push: --force-with-lease only · no destructive ops (ADR-0007)",
         ], C["yellow"]),
         ("h", "FORGE (gh) — PRs & issues, guarded", C["blue"]),
         n("pr list|view|create|merge · issue list|view|create|close", [
             "every mutation requires --expect-head <sha>",
         ], C["blue"]),
         ("strip", [
             ("head moved → stale_head · unmergeable → merge_blocked · release-x-y-z → release_boundary", "acc"),
             ("release approval stays a maintainer decision (ADR-0030)", "dim"),
         ], "#f85149"),
     ],
     "Three lanes over a pane's repository: read commands return structured status, files, diff, log and compare; local mutations are an allow-listed set (stage, unstage, commit, branch, upstream, fetch, push); forge operations go through the host gh CLI and every PR/issue mutation requires --expect-head so a moved head fails stale_head, and release-train branches are refused.")

# ---------------------------------------------------------------- others
spec("artifacts/register",
     "rebuildup.artifacts — register references to generated files",
     "deliver the path — never the content",
     [
         n("generated file", [
             "html · image · pdf · file — produced by agents/scripts",
         ], C["blue"]),
         n("register", [
             "state_copy (default): snapshot into plugin state",
             "path_ref (opt-in): external path + title/kind/refs",
         ], C["green"]),
         n("index + verify", [
             "list · get · search · verify · export — re-checks sha256/path",
             "missing_ref · owner_stale · oversize reported, never hidden",
         ], C["blue"]),
         n("deliver — the v1 attachment", [
             "stable absolute path → agent.prompt or pane.send_text",
         ], C["yellow"]),
         ("strip", [
             ("NEVER DOES: execute · render · proxy artifact content — isolated rendering is hoxay's job (ADR-0024)", "acc"),
             ("external path_ref files are never deleted; gc is dry-run-first", "dim"),
         ], "#f85149"),
     ],
     "register snapshots a file into plugin state (state_copy) or records an external path_ref. list/get/search/verify read and re-check the index with honest missing_ref/owner_stale/oversize reporting. deliver sends the artifact's stable absolute path to an agent or pane — the v1 attachment definition, since herdr has no structured attachment API. gc collects unreferenced records dry-run-first and never deletes external path_ref files; export emits the annotated index for hoxay sync. The plugin never executes, renders, or proxies artifact content.")

spec("automations/fire",
     "rebuildup.automations — external clocks fire idempotent runs",
     "no daemon — clocks and hooks call in, runs report honestly",
     [
         ("h", "EXTERNAL TRIGGERS — the plugin holds no clock", C["blue"]),
         pair(node("schedule install", ["launchd · systemd · schtasks", "tick · fire · watch"], C["blue"]),
              node("[[events]] hook + run-now", ["records pending mark only", "manual, never collides"], C["blue"])),
         n("fire path (ADR-0022)", [
             "idempotency key · misfire skip|run_once",
             "event marks: debounce → cooldown → max_fires",
         ], C["yellow"]),
         pair(node("agent.prompt → pane", ["deliver to existing agent"], C["green"]),
              node("agent.start → launch", ["fresh run + driver.state"], C["green"])),
         ("strip", [
             ("HONEST REPORTING — missed → derived, never reported as run · webhook → unsupported_schedule (ADR-0026)", "acc"),
             ("declined bursts → skipped runs (cooldown/max_fires) · session-namespaced state", "dim"),
         ], "#f85149"),
     ],
     "The plugin holds no clock and no daemon. External clocks call tick/fire; herdr event hooks record pending marks that the next tick drains. Runs deliver via agent.prompt or agent.start with automations provenance and honest driver.state reporting. Missed occurrences inside enabled windows are derived as missed at read time — never reported as having run. Webhook schedules are permanently unsupported in v1 (upstream gap, ADR-0026).")

spec("checkpoints/refs",
     "rebuildup.checkpoints — worktree snapshots as hidden git refs",
     "capture · list · diff · plan · restore safely",
     [
         n("worktree", [
             "tracked + staged + untracked files (.gitignore respected)",
         ], C["blue"]),
         n("create / save", [
             "temp GIT_INDEX_FILE only — real index/worktree untouched",
             "multi-repo save → shared group_id",
         ], C["green"]),
         n("hidden git ref", [
             "refs/herdr-plugins/checkpoints/<repo-key>/<id>",
             "kinds: manual · auto · pre_restore",
         ], C["yellow"]),
         n("restore · restore-group", [
             "captures pre_restore checkpoint FIRST, always",
             "shared-worktree isolation · --force bypasses safety checks",
         ], C["red"]),
         ("strip", [
             ("RETENTION — gc + prune, dry-run first; pre_restore protection window", "acc"),
             ("v1 limits: unborn HEAD → empty_repo · sparse refused · submodule contents not captured", "dim"),
         ], "#8b949e"),
     ],
     "create/save snapshot tracked modifications, staged content, and untracked files into a synthetic commit under refs/herdr-plugins/checkpoints via a temporary GIT_INDEX_FILE — the user's real index and worktree are never modified. restore always captures a mandatory pre-restore checkpoint first and refuses shared worktrees unless forced. list/show/diff/plan read the refs; gc and prune enforce retention with dry-run previews.")

spec("controls/guards",
     "rebuildup.controls — guarded agent.* commands",
     "identity echo + generation guards before any mutation",
     [
         n("command", [
             "send · command · wait · interrupt · read · rename · start",
             "thin stateless wrappers, one JSON doc on stdout",
         ], C["blue"]),
         n("resolve + guard", [
             "agent.get → full identity echo",
             "--expect-pane / --expect-state-seq / --expect-agent-session",
             "mismatch → stale_generation, BEFORE any mutation",
         ], C["yellow"]),
         n("herdr agent.* socket", [
             "prompt · wait · send_keys · read · rename · start",
         ], C["green"]),
         ("strip", [
             ("blocked agent → send fails requires_interactive_input, never sent", "acc"),
             ("interrupt/read are labeled PTY fallbacks — no dialog API (ADR-0019)", "dim"),
         ], "#f85149"),
     ],
     "Every controls command resolves a pane or agent name through agent.get, echoes the full identity, and applies optional generation guards — expect-pane, expect-state-seq, expect-agent-session — that abort with stale_generation before any mutation. Sends to a blocked agent fail requires_interactive_input; interrupt and read are labeled PTY-level fallbacks because herdr exposes no structured dialog or interrupt API.")

spec("conversations/pipeline",
     "rebuildup.conversations — transcripts become searchable data",
     "provider-owned files in, normalized events out — never PTY text",
     [
         ("h", "TRANSCRIPT SOURCES — provider-owned, never scrollback", C["blue"]),
         n("claude · codex · opencode", [
             "JSONL projects · rollout JSONL · opencode.db (ro)",
             "resolution: agent_session id + pane cwd",
         ], C["blue"]),
         n("index / refresh", [
             "byte-offset cursor + FNV-1a rewrite guard",
             "newline-terminated lines only",
         ], C["green"]),
         n("normalized events — append-only log", [
             "host/session/pane identity · agent_session · state_change_seq",
             "turn_index · model · usage",
         ], C["yellow"]),
         pair(node("history · paged", ["browse events"], "#8b949e"),
              node("search · usage · show", ["substring · sums · by id"], "#8b949e")),
         ("strip", [
             ("skipped transcripts report explicit reasons · stale agent_session → stale · missing data never fabricated", "acc"),
             ("TUI browser: sessions / history / search / gated reindex (open is read-only)", "dim"),
         ], "#8b949e"),
     ],
     "Provider-owned transcript stores (claude JSONL, codex rollout JSONL, opencode SQLite) are read — never PTY text — and normalized into structured events carrying the herdr identity observed at index time. Incremental indexing uses a byte-offset cursor plus an FNV-1a rewrite guard. Read surfaces are history, search, usage, and show; skipped transcripts and stale bindings are reported explicitly, never fabricated.")

spec("handoff/lifecycle",
     "rebuildup.handoff — records, strategies, honest lifecycle",
     "move work between agents without losing context",
     [
         n("handoff record", [
             "source pane + agent generation bound to a payload",
             "of references + bounded excerpts (no transcript copies)",
         ], C["blue"]),
         n("transfer strategy", [
             "native_resume · portable_context · checkpoint_ref · manual",
             "provider_hint stays opaque",
         ], C["yellow"]),
         n("execute", [
             "surface create + agent.start via herdr socket only",
             "native_resume→portable_context · --cleanup-on-failure",
         ], C["green"]),
         ("h", "STATUS LIFECYCLE — tracked honestly", "#8b949e"),
         pair(node("pending → ready → delivered", ["delivery verdict"], C["green"]),
              node("done · failed · superseded", ["terminal states"], C["red"])),
         ("strip", [
             ("delegation: create --parent → delegate → merge-back into parent's pane", "acc"),
             ("no PTY · no Agent Router calls · stale identity reported, never applied", "dim"),
         ], "#8b949e"),
     ],
     "Handoff records bind a source pane/agent generation to a payload of references plus a transfer strategy. Execute creates a target surface only through the herdr socket API, prefers native_resume with portable_context fallback, cleans up on failure, and tracks an honest status lifecycle. Delegation links parent and child records; merge-back delivers the child result into the parent's pane. Stale identity is reported, never applied.")

spec("machines/probe",
     "rebuildup.machines — read-only inventory of saved machines",
     "list is cached · probe is live and honest",
     [
         pair(node("list", [
             "herdr machine list --json", "+ last_probe metadata (cached)", "never probes live"], C["blue"]),
              node("probe <id> / --all", [
                  "fresh herdr spawn per call (45s)", "ambient HERDR_* stripped"], C["yellow"])),
         n("remote herdr", [
             "api snapshot → reachability · version · protocol",
             "plugin list → surface · unsupported = honest fallback",
         ], C["green"]),
         ("strip", [
             ("disabled → disabled, no SSH attempt · results recorded to plugin state", "acc"),
             ("SCOPE (ADR-0028): lifecycle stays with herdr machine · SSH auth is OpenSSH-owned", "dim"),
         ], "#8b949e"),
     ],
     "list merges herdr machine list with last-known probe metadata and never probes live. probe spawns a fresh herdr CLI per remote call with ambient HERDR context stripped, runs remote api snapshot for reachability and version/protocol, then remote plugin list for the plugin surface. Disabled machines report disabled without any SSH attempt; unsupported plugin surfaces are an honest fallback. No lifecycle, no credentials.")

spec("mcp/access",
     "rebuildup.mcp — stdio MCP for agents herdr did not start",
     "the client spawns it · selects a session · negotiates a level",
     [
         n("MCP client (not a herdr pane)", [
             "terminal Claude Code · Codex · IDE agents · bots",
             "no ambient herdr env → target must be selected (ADR-0025)",
         ], C["blue"]),
         n("bin/mcp serve — newline JSON-RPC 2.0", [
             "initialize · tools/* · resources/*",
             "events_subscribe / poll / wait / unsubscribe",
             "stdout = protocol only · diag → stderr · EOF exit",
         ], C["green"]),
         ("h", "ACCESS GATE — negotiated per session", C["yellow"]),
         pair(node("read-only", ["below-level calls", "fail", "capability_denied"], C["green"]),
              node("supervised < full", ["dispatch gated", "by level"], C["yellow"])),
         n("herdr sessions + plugin contracts", [
             "tools · resources · events over the socket",
         ], "#e6edf3"),
         ("strip", [
             ("remote HTTP/OAuth: out of v1 scope — herdr has no inbound surface (herdrdev/herdr#6199)", "acc"),
         ], "#f85149"),
     ],
     "serve is a per-client stdio MCP server: the client spawns it, selects a session explicitly, and negotiates an access level (read-only < supervised < full). Below-level calls fail capability_denied before dispatch. stdout is protocol-only newline-delimited JSON-RPC 2.0; the surface exposes herdr sessions, tools, and events_subscribe/poll/wait. Remote HTTP/OAuth is out of scope because herdr has no inbound surface.")

spec("projects/grouping",
     "rebuildup.projects — repos grouped into projects",
     "settings, pin/archive, t3.json scripts, honest run records",
     [
         n("repos", [
             "registered paths or discovered from session pane cwds",
         ], C["blue"]),
         n("project", [
             "multi-repo grouping · pin / archive / settings overrides",
         ], C["green"]),
         n("scripts", [
             "t3.json + settings/env/builtin layers · own herdr pane",
             "trusted repo content — executed with user privileges",
         ], C["yellow"]),
         n("run records — never fabricated", [
             "completion = durable scrollback marker:",
             "exit 0 / exit 1 / timeout / stopped / unknown",
         ], C["green"]),
         ("strip", [
             ("triggers drain lazily: worktree.created → next scripts cmd · inbox settled → runOnSettle/stopOnSettle", "acc"),
             ("pane-less worktrees report path/branch/dirty only — no diff data fabricated", "dim"),
         ], "#8b949e"),
     ],
     "Registered projects group one or more repos with settings, pin/archive state, and t3.json script definitions plus settings/env/builtin layers. Scripts run in a dedicated herdr pane with a structured completion marker (exit 0/1/timeout/stopped/unknown — never fabricated). Triggers drain lazily: worktree.created marks drain on the next scripts command, and inbox settle transitions drain the installed inbox transitions log for runOnSettle/stopOnSettle. Pane-less worktrees report path/branch/dirty only — no diff data is fabricated.")

spec("secrets/sinks",
     "rebuildup.secrets — bindings resolve to two sinks only",
     "declared references in, env values out — never persisted",
     [
         n("config.json bindings", [
             "name → env → infisical:<env>::<path>::<secret>",
             "no wildcards · no ambient harvest · HERDR_* names rejected",
         ], C["blue"]),
         n("resolve / run / inject", [
             "actions name bindings explicitly · via infisical CLI",
             "plugin stores no credentials itself",
         ], C["green"]),
         pair(node("sink 1 · run", [
             "wrapped child's environment", "values via env only — never argv"], C["green"]),
              node("sink 2 · inject", [
                  "surface-creation env params", "workspace/tab/pane (protocol 22)"], C["yellow"])),
         ("strip", [
             ("VALUE HANDLING (ADR-0027) — never persisted · logged · argv · emitted · TUI whitelists metadata", "acc"),
             ("every TUI mutation confirm-gated + capability/mutation_commands — fail closed", "dim"),
         ], "#f85149"),
     ],
     "Declared bindings in config.json map env var names to infisical references. Every CLI action names bindings explicitly; resolve shows metadata only. Resolved values have exactly two sinks — the wrapped child's environment via run, and herdr surface-creation env params via inject. Values are never persisted, logged, placed in argv, or emitted; the TUI whitelists metadata fields so value-shaped keys cannot reach the screen.")

spec("textgen/generate",
     "rebuildup.textgen — candidate text for six tasks",
     "generated, validated, returned — never applied",
     [
         n("six tasks", [
             "thread_title · branch_name · commit_message · pr_content",
             "review_guide* · next_prompt  (* = --allow-expensive opt-in)",
         ], C["blue"]),
         pair(node("agent path (default)", [
             "dedicated herdr pane: agent.start →", "prompt → read → cleanup",
             "visible · interruptible · herdr PTY"], C["green"]),
              node("api path (opt-in)", [
                  "OpenAI / Anthropic / compatible",
                  "keys: env var or keys/<id>.key",
                  "never logged or persisted (ADR-0018)"], C["yellow"])),
         n("validated candidate → returned to caller", [
             "strict per-task input allowlist + credential-pattern guard",
             "git tasks read context via rebuildup.git (--git-pane); --input wins",
         ], C["green"]),
         ("strip", [
             ("the plugin never runs git/forge ops and never applies results — callers adopt explicitly", "acc"),
             ("watch-next-prompt emits predicted prompts as JSONL events", "dim"),
         ], "#8b949e"),
     ],
     "Six tasks (thread_title, branch_name, commit_message, pr_content, review_guide, next_prompt) generate candidate text over two paths: agent (a dedicated herdr pane runs the provider agent — visible and interruptible) or api (opt-in HTTPS with a strict credential boundary). Input is a per-task JSON allowlist with credential-pattern guard; output is validated before return. The plugin never runs git/forge operations and never applies results — callers adopt explicitly; watch-next-prompt emits predicted prompts as JSONL events.")

spec("usage/sources",
     "rebuildup.usage — token numbers with honest labels",
     "provider-reported fields from the conversations index — never state files",
     [
         n("rebuildup.conversations index", [
             "normalized usage events via public read-only contract",
         ], C["blue"]),
         n("aggregation core", [
             "dedup on (session_key, event_id)",
             "breakdowns: provider / model / host / project / session / pane",
         ], C["green"]),
         ("h", "FOUR READ SURFACES", "#8b949e"),
         pair(node("usage · cost", [
             "token sums + cache + coverage", "estimate:true · LiteLLM rates"], C["green"]),
              node("quota · divergence", [
                  "subscription windows (cred-safe)", "quota vs measured — different_units, never reconciled"], C["yellow"])),
         ("strip", [
             ("HONESTY LABELS — missing/stale index counted in coverage, never zero · provider_reported_cost ≠ billing", "acc"),
             ("quota creds: in-memory only, never logged/persisted", "dim"),
         ], "#f85149"),
     ],
     "Usage aggregates provider-reported token fields from the conversations index — never state files. Four read surfaces: usage (sums by provider/model/host/project/session/pane), quota (subscription windows via provider endpoints under a credential boundary), cost (a LiteLLM-rate estimate always labeled estimate:true), and divergence (quota windows vs measured tokens, reported as different_units — never reconciled). Missing data is counted, never zero-fabricated.")


# ---------------------------------------------------------------- layout
def esc(s):
    return html.escape(s, quote=False)


def text(x, y, s, size=12, fill=C["txt"], weight=None, anchor=None, spacing=None):
    attrs = f'x="{x}" y="{y}" font-size="{size}" fill="{fill}"'
    if weight:
        attrs += f' font-weight="{weight}"'
    if anchor:
        attrs += f' text-anchor="{anchor}"'
    if spacing:
        attrs += f' letter-spacing="{spacing}"'
    return f'  <text {attrs}>{esc(s)}</text>'


def est_w(text, size):
    # conservative average advance for the proportional UI font
    return len(text) * size * 0.56


def wrap(text, size, max_w):
    words = text.split(" ")
    lines, cur = [], ""
    for w in words:
        cand = (cur + " " + w).strip()
        if cur and est_w(cand, size) > max_w:
            lines.append(cur)
            cur = w
        else:
            cur = cand
    if cur:
        lines.append(cur)
    return lines or [""]


def node_parts(title, lines, w):
    inner = w - 24
    tlines = wrap(title, 13.5, inner)
    body = []
    for item in lines:
        line, tone = item if isinstance(item, tuple) else (item, "")
        for wl in wrap(line, 12, inner):
            body.append((wl, tone))
    return tlines, body


def node_h(tlines, body):
    return 14 + len(tlines) * 16 + 8 + len(body) * 15 + 10


def render_node(title, lines, color, y, w=BW, x=MX):
    tlines, body = node_parts(title, lines, w)
    h = node_h(tlines, body)
    out = [f'  <rect x="{x}" y="{y}" width="{w}" height="{h}" rx="8" fill="{C["panel"]}" stroke="{color}"/>']
    for i, tl in enumerate(tlines):
        out.append(text(x + 12, y + 14 + (i + 1) * 16, tl, 13.5, C["txt"], "700"))
    base = y + 14 + len(tlines) * 16 + 8
    for i, (line, tone) in enumerate(body):
        fill = {"": C["txt"], "dim": C["dim"], "faint": C["faint"], "acc": color}[tone]
        out.append(text(x + 12, base + i * 15, line, 12, fill))
    return "\n".join(out), y + h


def render(spec_):
    # header block: wrap title/sub so nothing exceeds the viewBox
    tlines = wrap(spec_["title"], 16, BW - 16)
    slines = wrap(spec_["sub"], 12, BW - 16)
    y = 30 + len(tlines) * 20 + len(slines) * 16
    flow_prev_bottom = None
    arrows = []
    body = []
    for el in spec_["blocks"]:
        kind = el[0]
        if kind == "h":
            hlines = wrap(el[1], 11.5, BW - 16)
            y += 16
            for i, hl in enumerate(hlines):
                body.append(text(MX, y + 12 + i * 14, hl, 11.5, el[2], "700", spacing="1.5"))
            y += len(hlines) * 14 + 12
        elif kind == "n":
            if flow_prev_bottom is not None:
                arrows.append((flow_prev_bottom, y))
            s, y2 = render_node(el[1], el[2], el[3], y)
            body.append(s)
            y = y2 + 12
            flow_prev_bottom = y2
        elif kind == "pair":
            if flow_prev_bottom is not None:
                arrows.append((flow_prev_bottom, y))
            pw = (BW - 12) // 2
            t1, b1 = node_parts(el[1][0], el[1][1], pw)
            t2, b2 = node_parts(el[2][0], el[2][1], pw)
            h = max(node_h(t1, b1), node_h(t2, b2))
            s1, _ = render_node(el[1][0], el[1][1], el[1][2], y, w=pw, x=MX)
            s2, _ = render_node(el[2][0], el[2][1], el[2][2], y, w=pw, x=MX + pw + 12)
            body.append(s1 + "\n" + s2)
            y += h + 12
            flow_prev_bottom = y - 12
        elif kind == "strip":
            sl = []
            for item in el[1]:
                line, tone = item if isinstance(item, tuple) else (item, "")
                for wl in wrap(line, 11.5, BW - 24):
                    sl.append((wl, tone))
            h = 14 + len(sl) * 15 + 10
            body.append(f'  <rect x="{MX}" y="{y}" width="{BW}" height="{h}" rx="8" fill="{C["panel"]}" stroke="{el[2]}"/>')
            for i, (line, tone) in enumerate(sl):
                fill = {"": C["txt"], "dim": C["dim"], "faint": C["faint"], "acc": el[2]}[tone]
                body.append(text(MX + 12, y + 20 + i * 15, line, 11, fill))
            y += h + 16
            flow_prev_bottom = None
    H = y + 8
    svg = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" role="img" aria-labelledby="t d">',
           f'  <title id="t">{esc(spec_["title"])}</title>',
           f'  <desc id="d">{esc(spec_["desc"])}</desc>',
           '  <defs>',
           '    <marker id="arr" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">',
           f'      <path d="M0,0 L10,5 L0,10 z" fill="{C["dim"]}"/>',
           '    </marker>',
           '  </defs>',
           f'  <rect x="0.5" y="0.5" width="{W - 1}" height="{H - 1}" rx="12" fill="{C["bg"]}" stroke="{C["edge"]}"/>']
    for i, tl in enumerate(tlines):
        svg.append(text(MX, 30 + (i + 1) * 20, tl, 16, C["txt"], "700"))
    for i, sl2 in enumerate(slines):
        svg.append(text(MX, 30 + len(tlines) * 20 + (i + 1) * 16, sl2, 12, C["dim"]))
    for top, bottom in arrows:
        svg.append(f'  <line x1="{W - 36}" y1="{top + 2}" x2="{W - 36}" y2="{bottom - 4}" stroke="{C["dim"]}" stroke-width="1.5" marker-end="url(#arr)"/>')
    svg += body
    svg.append('</svg>')
    return "\n".join(svg) + "\n"


def main():
    for slug, s in SPECS.items():
        out = ROOT / f"{slug}.svg"
        out.parent.mkdir(parents=True, exist_ok=True)
        svg = render(s)
        out.write_text(svg)
        m = svg.split('viewBox="0 0 380 ')[1].split('"')[0]
        # bounds check: no text may estimate beyond the viewBox
        import re as _re, html as _h
        bad = []
        for tm in _re.finditer(r'<text x="([\d.]+)" y="[\d.]+" font-size="([\d.]+)"[^>]*>(.*?)</text>', svg):
            x, size, content = float(tm.group(1)), float(tm.group(2)), _h.unescape(tm.group(3))
            if x + est_w(content, size) > W + 2:
                bad.append(content[:50])
        if bad:
            raise SystemExit(f"{slug}: text overflow {bad}")
        print(f"{slug}.svg  viewBox {m}")


if __name__ == "__main__":
    main()
