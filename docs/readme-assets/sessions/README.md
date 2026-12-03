# README evidence assets — rebuildup.sessions

Visual evidence referenced by `plugins/sessions/README.md`. This
directory lives under `docs/readme-assets/` per
`docs/contracts/readme-visual-v1.md`: assets inside `plugins/<name>/`
count as source drift for the committed native payloads
(`scripts/check-binary-freshness.sh`).

## `cli-*.png` — terminal captures

Real output of the committed `bin/sessions` launcher
(`herdr-plugins.session/v1`, plugin `rebuildup.sessions` v0.1.0)
against an isolated `SESSION_STATE_DIR`. Some views are piped through
`jq` to keep the record readable; every command shown is the exact
invocation run.

| File | Shows |
| --- | --- |
| `cli-01-dispatch.png` | `adopt --from agent-router` mints `ses_…` at task dispatch |
| `cli-02-continue.png` | `bind` native session + `observe` resume + `continue-plan` |
| `cli-03-transfer-plan.png` | `handoff_record` external ref + `continue-plan` portable refs |
| `cli-04-transfer-bind.png` | transfer `observe` + `bind` second harness on same `ses_` |
| `cli-05-settle.png` | `fork` lineage + `close` + `list` |
| `cli-06-fail-closed.png` | `session_closed` and `stale_revision` refusals |
| `cli-07-history.png` | `history` — the append-only event log for a `ses_` id |

Regenerate:

```bash
./capture.sh ../../../plugins/sessions/bin/sessions /tmp/sessions-readme-out   # writes shots/*.txt
python3 render.py /tmp/sessions-readme-out/shots /tmp/sessions-readme-out/img
```

`render.py` needs Python 3 and headless Chrome
(`/Applications/Google Chrome.app` on macOS; set `CHROME` otherwise).
Session ids are minted fresh on each run — diffs in `ses_…` values are
expected.

## `gui-sessions-surface.png`

Render of the real hoxay `SessionsSurface` component
(`rebuildup/hoxay` `src/components/SessionsSurface.tsx`) via the
product story harness (`harness/story/run-web.ts`, headless Chrome,
light theme). The fixture uses contract-shaped `ses_…` ids
independent of the CLI captures above. The fixture render is read-only — GUI mutations are limited to the
`close`/`fork` allowlist with dialog confirm and CAS guards; expanded-row
`show` detail requires a live `plugin_call` and is not part of this
fixture.
