# README evidence assets — rebuildup.sessions

Visual evidence referenced by `plugins/sessions/README.md`. This
directory lives under `docs/readme-assets/` per
`docs/contracts/readme-visual-v1.md`: assets inside `plugins/<name>/`
count as source drift for the committed native payloads
(`scripts/check-binary_freshness.sh`).

## `sessions-*.png` — real terminal captures (Actual)

Pixel screenshots of the real `bin/sessions` binary running in
Terminal.app, captured with `screencapture -l<window>` against an
isolated `SESSION_STATE_DIR`. Router ids are fixture values; every
command and state transition is the real CLI path (`adopt` →
`bind`/`observe` → `continue-plan` → transfer `observe`/`bind` →
`fork`/`close` → fail-closed guards → `list`).

| File | Shows |
| --- | --- |
| `show_compact.png` | `show` after transfer: one `ses_` id with `omp` + `claude` bindings and the 4-step execution history |
| `settle.png` | `close` settles the parent (`status: closed`, revision 7); `list` shows it beside the active `fork` child |
| `guards.png` | `session_closed` and `stale_revision` refusals on real invocations |

Reproduce: run the same invocations as `capture.sh` with
`SESSION_STATE_DIR=<isolated dir>` in a real terminal.

## `transcripts/cli-*.png` — terminal transcript illustrations

Rendered text of the same real `bin/sessions` output
(`herdr-plugins.session/v1`, plugin `rebuildup.sessions` v0.1.0)
against an isolated `SESSION_STATE_DIR`, typeset by `render.py` —
transcript illustrations, not pixel screenshots; kept as technical
evidence. Some views are piped through `jq` to keep the record
readable; every command shown is the exact invocation run.

| File | Shows |
| --- | --- |
| `transcripts/cli-01_dispatch.png` | `adopt --from agent-router` mints `ses_…` at task dispatch |
| `transcripts/cli-02_continue.png` | `bind` native session + `observe` resume + `continue-plan` |
| `transcripts/cli-03_transfer_plan.png` | `handoff_record` external ref + `continue-plan` portable refs |
| `transcripts/cli-04_transfer_bind.png` | transfer `observe` + `bind` second harness on same `ses_` |
| `transcripts/cli-05_settle.png` | `fork` lineage + `close` + `list` |
| `transcripts/cli-06_fail_closed.png` | `session_closed` and `stale_revision` refusals |
| `transcripts/cli-07_history.png` | `history` — the append-only event log for a `ses_` id |

Regenerate:

```bash
./capture.sh ../../../plugins/sessions/bin/sessions /tmp/sessions-readme-out   # writes shots/*.txt
python3 render.py /tmp/sessions-readme-out/shots /tmp/sessions-readme-out/img
```

`render.py` needs Python 3 and headless Chrome
(`/Applications/Google Chrome.app` on macOS; set `CHROME` otherwise).
Session ids are minted fresh on each run — diffs in `ses_…` values are
expected.

## `gui_surface.png` — Fixture render

Render of the real hoxay `SessionsSurface` component
(`rebuildup/hoxay` `src/components/SessionsSurface.tsx`) via the
product story harness (`harness/story/run-web.ts`, headless Chrome,
light theme). The fixture uses contract-shaped `ses_…` ids
independent of the CLI captures above. The fixture render is
read-only — GUI mutations are limited to the `close`/`fork`
allowlist with dialog confirm and CAS guards; expanded-row `show`
detail requires a live `plugin_call` and is not part of this
fixture.
