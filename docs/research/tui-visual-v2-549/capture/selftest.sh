#!/bin/bash
# Rejection tests for cap.py (#596): abnormal captures MUST fail
# non-zero and MUST NOT write a png. Also includes one positive
# control (real git TUI fixture) proving the harness accepts a
# healthy capture.
#
# Requires CAP_PY (pyte + pyobjc-framework-Quartz), REPO (checkout
# with plugins/*/bin payloads), and the /tmp fixtures from README.md.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../../../.." && pwd)}"
CAP=$HERE/cap.py
PY="${CAP_PY:-python3}"
GITBIN=$REPO/plugins/git/bin/git
T=/tmp/cap-selftest
rm -rf "$T"; mkdir -p "$T"
PASS=0; FAIL=0

ok()   { PASS=$((PASS+1)); echo "PASS  $1"; }
bad()  { FAIL=$((FAIL+1)); echo "FAIL  $1"; }

expect_reject() { # desc out.png args...
  local desc=$1 out=$2; shift 2
  "$PY" "$CAP" selftest-dark dark "$T/$out" "$@" >/dev/null 2>"$T/$out.err"
  local rc=$?
  if [ $rc -ne 0 ] && [ ! -f "$T/$out" ]; then
    ok "$desc (rejected, rc=$rc: $(tail -1 "$T/$out.err"))"
  else
    bad "$desc (rc=$rc png=$([ -f "$T/$out" ] && echo yes || echo no))"
  fi
}

# 1. Positive control: real git TUI on the fixture repo must capture.
"$PY" "$CAP" git-dark dark "$T/git-ok.png" --settle 25 -- \
  "$GITBIN" tui --cwd /tmp/gitv2-fixture >/dev/null 2>"$T/git-ok.err"
if [ -f "$T/git-ok.png" ]; then
  ok "positive control git fixture capture"
else
  bad "positive control git fixture capture ($(tail -1 "$T/git-ok.err"))"
fi

# 2. Early exit: child process exits before ready -> reject.
expect_reject "early exit" early.png --settle 15 --surface git \
  --anchor gitv2-fixture -- /bin/sh -c 'echo hi; exit 3'

# 3. Startup error on screen: forbidden pattern -> reject.
expect_reject "startup error text" err.png --settle 15 --surface git \
  --anchor gitv2-fixture -- /bin/bash -c 'bogus_cmd_xyz_549; sleep 30'

# 4. Wrong state: real TUI but anchors that cannot match -> reject.
expect_reject "wrong state anchors" wrong.png --settle 12 --surface git \
  --anchor ZZZ_DEFINITELY_NOT_ON_SCREEN_549 -- "$GITBIN" tui --cwd /tmp/gitv2-fixture

# 5. Missing fixture: git repo path does not exist -> reject.
expect_reject "missing fixture" missing.png --settle 15 --surface git \
  -- "$GITBIN" tui --cwd /tmp/definitely-missing-549

echo "== $PASS passed, $FAIL failed =="
[ $FAIL -eq 0 ]
