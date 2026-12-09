# Session convergence residual RC — program #500 verification

Date: 2026-12-03 (UTC timestamps below are 2026-12-02 evening UTC).
Scope: residuals of program #491 — verification-environment pollution,
deleted-worktree persistent references, session-ID persistence regression,
and real cross-harness conversation continuation.

Isolated herdr session: `rc500` (`scripts/herdr-isolated.sh rc500`,
socket under `/tmp/herdr-iso-rc500`). Binaries: `target/debug` builds of
`sessions`/`handoff` from `release-0-13-0` HEAD (`04bc78c`).

## 1. OAuth credential re-identification and deletion

The stray `openai-codex` OAuth row reported after the #491 RC was
re-identified before deletion, per program #500's condition:

- `auth_credentials` contained exactly **one** row total
  (`provider=openai-codex`, `credential_type=oauth`,
  `created_at=1796232761` = 2026-12-02 17:32:41 UTC).
- `auth_change_revision` = `1|1` — the profile's auth store had **no
  prior credential write ever**; the row is the first and only auth
  change on record.
- `created_at` falls inside the first portable-transfer window (~17:30–
  17:36 UTC) during which the omp onboarding wizard visibly displayed
  "Signed in to ChatGPT Plus / Credentials saved".

Conclusion: the row was created by this verification run (the wizard
auto-imported the codex login). It was deleted; the auth store is back
to its pre-test empty state. No pre-existing credential was touched
(none existed in that profile).

## 2. Deleted-worktree persistent reference — fixed

`models.yml` managed by `prepareOmpWorker` embedded
`import.meta.dir`-relative `infisical-key.sh` — an absolute path inside
whatever checkout launched the agent. A launch from a temporary
worktree (`dotfiles-285`) left the real `dotfiles-omp-groq` profile
pointing at a deleted path.

Fix (dotfiles#289 → PR #290, merged `d6b4ade`): the persisted
`apiKey: "!…"` command now always references the canonical
`~/.dotfiles/script/agent/infisical-key.sh` — the same convention the
remote branch already used. Regression assertion added to
`test_logfare_route` (`/.dotfiles/script/agent/infisical-key.sh`).

## 3. Harness config/auth-store isolation — established

The #491 RC polluted the real `dotfiles-omp-groq` profile because the
omp launcher manages profiles under the real `~/.omp/profiles/`. For
this RC, every harness ran with isolated config/auth roots:

| Harness | Isolation mechanism |
| --- | --- |
| herdr itself | `scripts/herdr-isolated.sh rc500` (XDG + socket pins) |
| sessions plugin | `--state-dir /tmp/rc500-ses` (by design, caller-independent) |
| handoff plugin | `XDG_STATE_HOME` pin → state under `/tmp/herdr-iso-rc500` |
| codex | `CODEX_HOME=/tmp/rc500-codex` + copied `auth.json` (deleted after) |
| claude | `CLAUDE_CONFIG_DIR=/tmp/rc500-claude` + copied `.credentials.json` |
| opencode | isolated `XDG_DATA_HOME`/`XDG_CONFIG_HOME` + copied `auth.json`/`opencode.json` |
| pi | `PI_CODING_AGENT_DIR=/tmp/rc500-pi/agent` + copied `auth.json`/`models.json`/`settings.json` |

Residual risk (documented at the time; **enforced since #505**):
first-run onboarding wizards (omp `OMP_SKIP_SETUP`, claude trust
dialog) still write into the profile dir they are pointed at —
isolation must cover the harness config root, not just herdr.
`scripts/herdr-isolated.sh` now pins `CODEX_HOME`,
`CLAUDE_CONFIG_DIR`, `PI_CODING_AGENT_DIR`, and `PI_CONFIG_DIR` (the
omp `--profile` root override — `<PI_CONFIG_DIR>/profiles/<name>/agent`)
under `$ROOT/harness/` by default, so harnesses cannot resolve real
profiles; credential copying is explicit opt-in via `--seed-auth`.
Agent panes also inherit the user's shell rc PATH; mise shims break
under isolated XDG, so pane `PATH` was augmented with direct binary
paths (`target/debug` symlinks for `claude`/`codex`/`opencode`/`pi`).

## 4. Session-ID persistence — regression verified (reused + re-run)

Archive-tier retention from #493 is unchanged on `release-0-13-0`:

- Reused #491 RC evidence: 2010-session synthetic store → 2000 live /
  5000 archived cap, `show`/`history`/reverse lookups resolve archived
  ids, `dropped_total` reported honestly, no daemon added.
- Regression re-run: `bun test tests/sessions/native.test.ts
  tests/handoff/native.test.ts` → 56 pass / 0 fail on current payloads.

Persistent session IDs are never evicted from the live tier; archive
overflow beyond 5000 is the documented, honest bound.

## 5. Cross-harness conversation continuation — PROOF

Chain (all on isolated `rc500`):

1. `sessions create` → `ses_01M8W294D4BM3WG7WPEB8M0CTK`;
   `observe --runtime manual --external handoff_record=ho-mx6hy7op-f2d8fd2c`
   (H1 carried the "Project Nighthawk" context: JSON→SQLite migration,
   ULID ids, codename `heron`, open tombstone-write question).
2. `continue-plan` → top-level `portable_context_refs`
   (`[{kind: handoff_record, value: ho-mx6hy7op-f2d8fd2c}]`),
   `resume: []` — the binding-less path fixed in #495.
3. `handoff create w1:p1 --session-id ses_… --strategy portable_context
   --handoff ho-mx6hy7op-f2d8fd2c --provider pi` →
   `ho-mx6j0fpv-e3c4a2df` (payload refs: `logical_session` +
   `handoff_record`).
4. `handoff execute --dry-run` → materialized `prompt_text`
   (preamble + ref list + excerpt).
5. `herdr agent prompt pi-rc500 <prompt_text>` → pi (different harness
   than the omp workers of the #491 RC) received it, then resolved the
   refs itself via `handoff`/`sessions` CLIs and answered correctly:
   project = Nighthawk retrospective, decision = SQLite migration + ULID
   + codename heron, open question = archive-tier tombstone writes.
   Verified in pi's session transcript
   (`/tmp/rc500-pi/agent/sessions/--private-tmp--/*.jsonl`).
6. `handoff settle ho-mx6j0fpv-e3c4a2df --outcome delivered` → record
   `delivered`.

Cross-harness matrix actually exercised:

| Target harness | Prompt delivery | LLM turn |
| --- | --- | --- |
| pi | PASS (`agent_prompted`) | **PASS** — resolved refs, correct continuation |
| codex | PASS (`agent_prompted`, visible in TUI) | blocked: ChatGPT usage limit (quota, environmental) |
| claude | PASS (`agent_prompted`) | blocked: account billing error (environmental) |
| opencode | n/a | infra: isolated instance crashed on background-server port conflict with the user's running `opencode serve` |

The contract mechanism is harness-agnostic and is now proven with a
real completed turn on a non-omp harness. The codex/claude/opencode
cells remain environmentally unproven, not contract-defective.

## Residuals recorded

- `handoff settle` recomputes `decide_strategy` and therefore requires
  a resolvable provider kind: records created from provider-less source
  panes need `--provider` at `create` time (sets `provider_hint`). This
  is existing contract behavior; the Router always supplies a provider
  context. Worth a contract-doc note if external callers hit it.
- First-run harness onboarding can still write into whatever profile
  root it is given — verification isolation must cover harness config
  dirs (section 3). **Resolved by #505**: `scripts/herdr-isolated.sh`
  now pins harness config/auth roots by default (see section 3); the
  residual is closed at the execution layer, not by procedure.
- Provider quota is orthogonal to transfer correctness (same conclusion
  as #491's HTTP 413).

## Program #503 close-out

The design defects recorded by this verification are resolved:

- **Session-ID loss at the archive cap** (#504, PR #506): the archive
  tier is now two-level. `state.json` keeps the hot `MAX_ARCHIVED`
  (5000) records; overflow spills oldest-first into `archive.d/<id>.json`
  files that are never dropped. `max_archived` bounds only the hot
  tier; the spill tier is unbounded and read-only — every lookup path
  (`show`, `history`, reverse lookups, `continue-plan`, `list
  --archived`) resolves spilled records, and `dropped` accounting no
  longer loses IDs. Contract: `docs/contracts/continuation/session-v1.md` §Record
  cap. Regression: `tests/sessions/native.test.ts` "archive spill
  tier (#503)".
- **Router cross-harness continuation** (dotfiles#291, dotfiles PR
  #292): `agent task transfer <task-id> --harness <key>` resolves
  `portable_context_refs` via `continue-plan`, creates a
  `portable_context` handoff from the recorded source pane,
  materializes the prompt via `execute --dry-run`, starts a fresh herdr
  worker on the target kind (forwards pinned harness isolation env),
  settles the handoff `delivered`/`failed`, then observes and binds the
  native session under the target harness namespace. Fail-closed on
  every prerequisite; blocked/stalled prompts settle `failed`, never a
  fabricated `delivered`. Doc: dotfiles `docs/agent-launcher.md`.
- **Verification isolation enforced by the runtime** (#505, PR #507):
  `scripts/herdr-isolated.sh` pins `CODEX_HOME`, `CLAUDE_CONFIG_DIR`,
  `PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR` (the omp `--profile` root
  override) and the opencode XDG stores under `$ROOT/harness/` by
  default, so harnesses cannot resolve real profiles during isolated
  runs. `--seed-auth` is the explicit opt-in for copying real
  credentials into the isolated roots (one-way; real stores are never
  modified); `--no-harness-iso` is the justified escape hatch.
  Regression: `tests/repo/herdr-isolated.test.ts` (6 cases).
