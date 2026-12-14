#!/bin/bash
# Rejection tests for cap.py (#596, hardened #549 R3-01): abnormal
# captures MUST fail non-zero and MUST NOT write a png. Includes a
# positive control (real git TUI fixture) and a ptylog echo-leak
# regression (SGR mouse input must never paint as text).
#
# Requires CAP_PY (pyte + pyobjc-framework-Quartz), REPO (checkout
# with plugins/*/bin payloads). The git fixture is rebuilt
# deterministically under /tmp/git-tui-repo when missing.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../../../.." && pwd)}"
CAP=$HERE/cap.py
PTYLOG=$HERE/ptylog.py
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

# Deterministic git fixture matching the data-bearing anchors in
# anchors.json ("git-tui-repo", "staged (1)", "src/lib.rs",
# "src/scratch.txt"). Rebuilt only when absent so live captures that
# share the repo are not disturbed mid-run.
FIX=/tmp/git-tui-repo
if [ ! -d "$FIX/.git" ]; then
  mkdir -p "$FIX/src"
  cd "$FIX" || exit 1
  git init -q -b main
  git config user.email selftest@example.com
  git config user.name selftest
  printf 'pub fn util_add(a: i32, b: i32) -> i32 {\n    a + b\n}\n' > src/lib.rs
  printf 'fn main() {\n    println!("hi");\n}\n' > src/main.rs
  git add -A && git commit -qm init
  printf 'pub fn util_mul(a: i32, b: i32) -> i32 {\n    a * b\n}\n' >> src/lib.rs
  git add src/lib.rs
  printf 'fn main() {\n    println!("hi again");\n}\n' > src/main.rs
  printf 'fn scratch() {}\n' > src/scratch.txt
fi

# 1. Positive control: real git TUI on the fixture repo must capture.
"$PY" "$CAP" git-dark dark "$T/git-ok.png" --settle 25 --surface git -- \
  "$GITBIN" tui --cwd "$FIX" >/dev/null 2>"$T/git-ok.err"
if [ -f "$T/git-ok.png" ]; then
  ok "positive control git fixture capture"
else
  bad "positive control git fixture capture ($(tail -1 "$T/git-ok.err"))"
fi

# 2. Early exit: child process exits before ready -> reject.
expect_reject "early exit" early.png --settle 15 --surface git \
  -- /bin/sh -c 'echo hi; exit 3'

# 3. Startup error on screen: forbidden pattern -> reject.
expect_reject "startup error text" err.png --settle 15 --surface git \
  -- /bin/bash -c 'bogus_cmd_xyz_549; sleep 30'

# 4. Wrong state: real TUI but anchors that cannot match -> reject.
expect_reject "wrong state anchors" wrong.png --settle 12 --surface git \
  --anchor ZZZ_DEFINITELY_NOT_ON_SCREEN_549 -- "$GITBIN" tui --cwd "$FIX"

# 5. Missing fixture: git repo path does not exist -> reject.
expect_reject "missing fixture" missing.png --settle 15 --surface git \
  -- "$GITBIN" tui --cwd /tmp/definitely-missing-549

# 6. Populated-scenario error screen (#549 R3-01): chrome + error text
#    must be rejected even though header/actions look plausible.
expect_reject "session_unreachable error screen" unreachable.png \
  --settle 15 --surface artifacts \
  -- /bin/sh -c 'printf "\033[?1049h\033[2J"; printf " artifacts — session iso549 · 5/5    register   gc   verify   search   refresh\nlist failed — R to retry\nsession_unreachable: herdr session unreachable: ambient HERDR_SOCKET_PATH\n"; sleep 30'

# 7. Chrome-only screen: header/actions present but NO data-bearing
#    anchors -> reject (the round-3 artifacts failure mode).
expect_reject "chrome-only missing data anchors" chrome.png \
  --settle 10 --surface artifacts \
  -- /bin/sh -c 'printf "\033[?1049h\033[2J"; printf " artifacts — session iso549 · 5/5    register   gc   verify   search   refresh\n enter detail · / filter · s search · n register · g gc · v verify · r refresh · ? help · q quit\n"; sleep 30'

# 8. ptylog echo-leak regression (#549 R3-01): SGR mouse reports
#    injected into ptylog stdin must NOT echo back on the window PTY.
"$PY" - "$PTYLOG" <<'PYEOF'
import os, pty, select, subprocess, sys, time
ptylog = sys.argv[1]
master, slave = pty.openpty()
p = subprocess.Popen(
    [sys.executable, ptylog, "/tmp/cap-selftest/echo.typescript",
     "/tmp/cap-selftest/echo.exit", "--", "sleep", "30"],
    stdin=slave, stdout=slave, stderr=slave, close_fds=True)
os.close(slave)
time.sleep(0.5)
os.write(master, b"\x1b[<35;49;15M\x1b[<35;49;15m")
time.sleep(1.0)
leaked = b""
while True:
    r, _, _ = select.select([master], [], [], 0.3)
    if not r:
        break
    try:
        chunk = os.read(master, 4096)
    except OSError:
        break
    if not chunk:
        break
    leaked += chunk
p.terminate()
if leaked:
    print(f"FAIL  ptylog echo leak: {leaked!r}")
    sys.exit(1)
print("PASS  ptylog echo leak (no bytes echoed)")
PYEOF
[ $? -eq 0 ] && PASS=$((PASS+1)) || FAIL=$((FAIL+1))

# 9. Keystroke injection channel (#619): bytes written to the
#    PTYLOG_INJECT fifo must reach the child's stdin — `cat` echoes
#    them back through the PTY master.
"$PY" - "$PTYLOG" <<'PYEOF'
import os, pty, select, subprocess, sys, time
ptylog = sys.argv[1]
fifo = "/tmp/cap-selftest/inject.fifo"
try:
    os.mkfifo(fifo)
except FileExistsError:
    pass
env = dict(os.environ, PTYLOG_INJECT=fifo)
master, slave = pty.openpty()
p = subprocess.Popen(
    [sys.executable, ptylog, "/tmp/cap-selftest/inj.typescript",
     "/tmp/cap-selftest/inj.exit", "--", "cat"],
    stdin=slave, stdout=slave, stderr=slave, close_fds=True, env=env)
os.close(slave)
time.sleep(0.5)
wd = os.open(fifo, os.O_WRONLY)
os.write(wd, b"inject-probe-549\n")
os.close(wd)
deadline = time.time() + 5
got = b""
while time.time() < deadline and b"inject-probe-549" not in got:
    r, _, _ = select.select([master], [], [], 0.5)
    if r:
        try:
            got += os.read(master, 4096)
        except OSError:
            break
p.terminate()
if b"inject-probe-549" in got:
    print("PASS  ptylog inject fifo reaches child stdin")
    sys.exit(0)
print(f"FAIL  ptylog inject fifo: child never saw probe ({got!r})")
sys.exit(1)
PYEOF
[ $? -eq 0 ] && PASS=$((PASS+1)) || FAIL=$((FAIL+1))

# 10. --send requires --send-anchor: cap.py must refuse before any
#     window opens.
"$PY" "$CAP" selftest-send dark "$T/send.png" --settle 5 \
  --send $'\r' -- /bin/true >/dev/null 2>"$T/send.err"
rc=$?
if [ $rc -ne 0 ] && [ ! -f "$T/send.png" ]; then
  ok "--send without --send-anchor rejected (rc=$rc)"
else
  bad "--send without --send-anchor (rc=$rc)"
fi

# 11. Manifest validation (#619): a tampered manifest copy must fail
#     --assets-only; the committed manifests must pass --validate.
MANIFEST=$REPO/docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels/manifest.json
if [ -f "$MANIFEST" ]; then
  "$PY" "$HERE/manifest.py" --validate --assets-only "$MANIFEST" \
    >/dev/null 2>&1
  rc=$?
  if [ $rc -eq 0 ]; then
    ok "manifest --assets-only clean copy validates"
  else
    bad "manifest --assets-only clean copy validates (rc=$rc)"
  fi
  # The tampered copy must live next to the assets: --assets-only
  # resolves asset paths relative to the manifest's own directory.
  TAMPERED=$(dirname "$MANIFEST")/.manifest-tampered.json
  cp "$MANIFEST" "$TAMPERED"
  "$PY" - "$TAMPERED" <<'PYEOF'
import json, sys
p = sys.argv[1]
d = json.load(open(p))
for e in d.get("captures", d.get("assets", [])):
    if isinstance(e, dict) and e.get("image_sha256"):
        e["image_sha256"] = "0" * 64
        break
json.dump(d, open(p, "w"))
PYEOF
  "$PY" "$HERE/manifest.py" --validate --assets-only "$TAMPERED" \
    >/dev/null 2>&1
  rc=$?
  rm -f "$TAMPERED"
  if [ $rc -ne 0 ]; then
    ok "manifest tampered digest rejected (rc=$rc)"
  else
    bad "manifest tampered digest rejected (rc=$rc)"
  fi
else
  echo "SKIP  manifest validation tests (manifest.json not generated yet)"
fi

echo "== $PASS passed, $FAIL failed =="
[ $FAIL -eq 0 ]
