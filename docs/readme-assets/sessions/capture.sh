#!/usr/bin/env bash
# Regenerate the README terminal transcripts (shots/*.txt) against the
# committed `bin/sessions` launcher with an isolated SESSION_STATE_DIR.
# PNG rendering is a separate step (see README.md in this directory).
#
# Usage: ./capture.sh <path-to-sessions-binary> <out-dir>
#   e.g. ./capture.sh ../../../plugins/sessions/bin/sessions /tmp/out
# Requires: jq on PATH.
set -euo pipefail
BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
mkdir -p "$OUT/shots"
export SESSION_STATE_DIR="$(mktemp -d /tmp/sessions-readme-state.XXXXXX)"
trap 'rm -rf "$SESSION_STATE_DIR"' EXIT

TASK=task-2026-12-03T09-12-44-101Z-a1b2c3d4
ATTEMPT="omp.groq#openai/gpt-oss-120b##${TASK}"
TATTEMPT="${TASK}:transfer:claude"
REPO=/Users/dev/work/example-repo
HO=ho-mx6f6dvo-057b2543

# shot <file> <command> — echoes the exact command line (binary shown as
# `sessions`), then its output.
shot() {
  local f=$1; shift
  local disp="$*"; disp="${disp//$BIN/sessions}"
  { echo "$ $disp"; echo; bash -c "$*" 2>&1 || true; echo; } >> "$OUT/shots/$f"
}
rm -f "$OUT"/shots/*.txt

# Dispatch: what the Agent Router records at `agent task run` (revision 1).
shot 01-dispatch.txt \
  "$BIN adopt --from agent-router --task $TASK --attempt '$ATTEMPT' --runtime herdr --route omp.groq --cwd $REPO"
SES=$(sed -n 's/.*"id": "\(ses_[^"]*\)".*/\1/p' "$OUT/shots/01-dispatch.txt" | head -1)
[ -n "$SES" ] || { echo "adopt failed; see $OUT/shots/01-dispatch.txt" >&2; exit 1; }

# Continue on the same harness: native binding, resume observation, plan.
shot 02-bind.txt \
  "$BIN bind $SES --native omp=omp-sess-9f2c1d4e7a --source observed --expected-revision 1 | jq '{id:.session.id,revision:.session.revision,bindings:[.session.bindings[]|{kind,session_namespace,session_ref,status}]}'"
shot 02-observe.txt \
  "$BIN observe $SES --runtime herdr --route omp.groq --surface agent_router --surface-ref task=$TASK --surface-ref attempt=$ATTEMPT --note 'native resume of task $TASK: worker generation 2 completed' --expected-revision 2 | jq '{revision:.session.revision,executions:[.session.executions[]|{seq,intent,runtime,route,note}]}'"
shot 02-plan.txt "$BIN continue-plan $SES"

# Transfer to another harness: portable context ref, plan, new execution,
# second-harness binding — all on the SAME ses_ id.
shot 03-handoff-ref.txt \
  "$BIN observe $SES --runtime herdr --route claude --external handoff_record=$HO --note 'portable context materialized as handoff $HO' --expected-revision 3 | jq '{revision:.session.revision,external_refs:.session.external_refs}'"
shot 03-plan.txt "$BIN continue-plan $SES"
shot 03-transfer-observe.txt \
  "$BIN observe $SES --runtime herdr --route claude --surface agent_router --surface-ref task=$TASK --surface-ref attempt=$TATTEMPT --external agent_router_attempt=$TATTEMPT --note 'portable context transfer of task $TASK to harness claude' --expected-revision 4 | jq '{revision:.session.revision,executions:[.session.executions[]|{seq,intent,runtime,route,note}]}'"
shot 03-bind.txt \
  "$BIN bind $SES --native claude=4f8a2c1e-9b7d-4e2a-8c1f-3d5e6a7b8c9d --source observed --cwd $REPO --expected-revision 5 | jq '{revision:.session.revision,bindings:[.session.bindings[]|{kind,session_namespace,session_ref,status,cwd}]}'"
shot 03-show.txt \
  "$BIN show $SES | jq '{id:.session.id,status:.session.status,revision:.session.revision,bindings:[.session.bindings[]|{kind,session_namespace,session_ref,status}],executions:[.session.executions[]|{seq,intent,runtime,route,note}],external_refs:.session.external_refs,parent:.session.parent}'"

# Settle + lineage + fail-closed guards.
shot 04-fork.txt \
  "$BIN fork $SES --relationship branch --note 'follow-up investigation on the same objective' --cwd $REPO | jq '{id:.session.id,revision:.session.revision,status:.session.status,origin:.session.origin,parent:.session.parent}'"
CHILD=$(sed -n 's/.*"id": "\(ses_[^"]*\)".*/\1/p' "$OUT/shots/04-fork.txt" | head -1)
[ -n "$CHILD" ] || { echo "fork failed; see $OUT/shots/04-fork.txt" >&2; exit 1; }
shot 04-close.txt \
  "$BIN close $SES --note 'task delivered; logical session settled' --expected-revision 6 | jq '{id:.session.id,status:.session.status,revision:.session.revision}'"
shot 04-closed-guard.txt \
  "$BIN observe $SES --runtime herdr --route omp.groq --note 'late observation after close' --expected-revision 99"
shot 04-stale.txt \
  "$BIN bind $CHILD --native claude=00000000-0000-4000-8000-000000000000 --expected-revision 999"
shot 04-list.txt "$BIN list --limit 10"
shot 04-history.txt "$BIN history $SES"

echo "transcripts written to $OUT/shots"
