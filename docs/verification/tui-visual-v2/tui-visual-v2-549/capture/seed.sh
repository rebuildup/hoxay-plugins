#!/bin/bash
# Seed the /tmp fixture tree and socket stubs from the committed
# fixtures in ./fixtures/tmp (#619 / #549 R4).
#
# Every real-pixel capture depends on fixture state that used to live
# only under /tmp — unverifiable offline and unreproducible on a fresh
# machine. This script mirrors the committed fixture tree into /tmp
# (the paths run-all.sh and anchors.json were built around), rebuilds
# the git-tui-repo fixture from its committed patch + worktree files,
# creates the empty runtime dirs git cannot track, and starts any
# missing socket-stub.py servers idempotently.
#
# Usage: capture/seed.sh [--force]     (--force rebuilds /tmp/git-tui-repo)
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../../../.." && pwd)}"
FX="$HERE/fixtures/tmp"
STUB="$REPO/spikes/socket-stub.py"
PY="${CAP_PY:-python3}"
FORCE="${1:-}"

sync_dir() { # sync_dir <fixture-subdir> <tmp-target>
  local src="$FX/$1" dst="/tmp/$2"
  [ -d "$src" ] || { echo "seed: missing fixture $src" >&2; return 1; }
  mkdir -p "$dst"
  rsync -a --delete --exclude '*.sock' --exclude '*.log' \
    "$src/" "$dst/"
}

sync_file() { # sync_file <fixture-file> <tmp-target>
  local src="$FX/$1" dst="/tmp/$2"
  [ -f "$src" ] || { echo "seed: missing fixture $src" >&2; return 1; }
  cp "$src" "$dst"
}

# --- fixture file/dir sync (rsync --delete keeps /tmp honest; *.sock
# and *.log are runtime artifacts, never fixture content) ---
sync_file conv-tui-snapshot.json conv-tui-snapshot.json
sync_file artifacts-tui-snapshot.json artifacts-tui-snapshot.json
for d in conv-tui-state usage-tui549 inbox-tui549 artifacts-tui-state \
         secrets-tui-state secrets-tui-config machines-tui-state \
         projects-tui-state projects-tui-config projects-tui-repos \
         auto-tui-state auto-tui549 ckpt-tui-state handoff-tui-state \
         handoff-tui549 textgen-tui-xdg git-forge-tui549; do
  sync_dir "$d" "$d"
done
# herdr-iso-tui549 carries tool installs + runtime state we must not
# touch — only the committed controls/projects snapshot dirs sync.
mkdir -p /tmp/herdr-iso-tui549
sync_dir herdr-iso-tui549/controls herdr-iso-tui549/controls
sync_dir herdr-iso-tui549/projects herdr-iso-tui549/projects

# --- empty runtime dirs (untracked by git; plugins/stubs need them) ---
mkdir -p \
  /tmp/inbox-tui549/xdg-config /tmp/inbox-tui549/xdg-data \
  /tmp/usage-tui549/xdg-data \
  /tmp/conv-tui-xdg/herdr/sessions/iso549 \
  /tmp/artifacts-tui-xdg/herdr/sessions/iso549 \
  /tmp/secrets-tui-xdg/herdr/sessions/iso549 \
  /tmp/auto-tui-config /tmp/ckpt-tui-config \
  /tmp/textgen-tui-xdg/config/herdr/sessions/evidence \
  /tmp/textgen-tui-xdg/state /tmp/textgen-tui-xdg/data \
  /tmp/git-forge-tui549

# --- git-tui-repo: rebuild from committed patch + worktree overlay ---
GITFX="$FX/git-tui-repo"
if [ "$FORCE" = "--force" ] || [ ! -f /tmp/git-tui-repo/.git/HEAD ]; then
  rm -rf /tmp/git-tui-repo
  mkdir -p /tmp/git-tui-repo
  git -C /tmp/git-tui-repo init -q -b main
  git -C /tmp/git-tui-repo -c user.name=fixture -c user.email=fixture@example.com \
    am -q "$GITFX/commits.patch"
  cp -R "$GITFX/worktree/src" /tmp/git-tui-repo/
  git -C /tmp/git-tui-repo add src/lib.rs   # staged modification
  # src/main.rs stays unstaged-modified, src/scratch.txt untracked —
  # matching the fixture state the captures were validated against.
fi

# --- socket stubs: start any that are not already serving ---
# sock|snapshot-fixture (paths under fixtures/tmp)
STUBS=$(cat <<'EOF'
/tmp/conv-tui-xdg/herdr/sessions/iso549/herdr.sock|conv-tui-snapshot.json
/tmp/artifacts-tui-xdg/herdr/sessions/iso549/herdr.sock|artifacts-tui-snapshot.json
/tmp/secrets-tui-xdg/herdr/sessions/iso549/herdr.sock|conv-tui-snapshot.json
/tmp/herdr-iso-tui549/controls/herdr.sock|herdr-iso-tui549/controls/snapshot.json
/tmp/herdr-iso-tui549/projects/herdr.sock|herdr-iso-tui549/projects/snapshot.json
/tmp/usage-tui549/herdr.sock|usage-tui549/snapshot.json
/tmp/inbox-tui549/herdr.sock|inbox-tui549/snapshot.json
/tmp/git-forge-tui549/herdr.sock|git-forge-tui549/snapshot.json
/tmp/auto-tui549/herdr.sock|auto-tui549/snapshot.json
/tmp/handoff-tui549/herdr.sock|handoff-tui549/snapshot.json
/tmp/textgen-tui-xdg/config/herdr/sessions/evidence/herdr.sock|textgen-tui-xdg/snapshot.json
EOF
)
echo "$STUBS" | while IFS='|' read -r sock snap; do
  [ -n "$sock" ] || continue
  mkdir -p "$(dirname "$sock")"
  if pgrep -f "socket-stub.py $sock" >/dev/null 2>&1; then
    continue
  fi
  echo "seed: starting stub $sock"
  nohup "$PY" "$STUB" "$sock" "$FX/$snap" >/dev/null 2>&1 &
done
sleep 0.3
echo "seed: fixtures ready"
