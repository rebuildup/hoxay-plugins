#!/bin/bash
# Real-pixel capture batch: all TUI surfaces x dark/light themes.
#
# Requires (see README.md):
#   CAP_PY  - python with pyte + pyobjc-framework-Quartz
#   REPO    - hoxay-plugins checkout containing plugins/*/bin payloads
#             (default: git toplevel of this script's repo)
#   fixtures under /tmp (see README.md "Fixtures")
#
# Usage: CAP_PY=/path/to/python REPO=/path/to/checkout ./run-all.sh [surface ...]
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../../../.." && pwd)}"
OUT=$REPO/docs/research/tui-visual-v2-549/real-pixels
CAP=$HERE/cap.py
PY="${CAP_PY:-python3}"
GHSTUB=$REPO/spikes/git-tui/gh-stub
HERDR_BIN="${HERDR_BIN:-$HOME/.local/share/mise/installs/herdr/0.9.5/herdr}"
MHERDR=$REPO/spikes/machines-tui/herdr-stub/herdr

# Optional surface filter: ./run-all.sh git usage ...
ONLY="${@:-}"
want() { [ -z "$ONLY" ] || [[ " $ONLY " == *" $1 "* ]]; }

cap() { # name theme outfile --settle N --cwd D env... -- argv...
  local name=$1 theme=$2 out=$3; shift 3
  echo "=== $name $theme"
  "$PY" "$CAP" "$name-$theme" "$theme" "$OUT/$out" --meta "$OUT" "$@" \
    || echo "FAIL $name $theme"
}

for theme in dark light; do

want git && cap git $theme git-$theme.png --settle 20 -- \
  $REPO/plugins/git/bin/git tui --cwd /tmp/gitv2-fixture

want git-forge && cap git-forge $theme git-forge-$theme.png --settle 20 --cwd $REPO \
  PATH=$GHSTUB:\$PATH \
  HERDR_SOCKET_PATH=/tmp/git-forge-tui549/herdr.sock \
  HERDR_BIN_PATH=$HERDR_BIN \
  HERDR_TUI_PANE_ID=w1:p1 \
  -- $REPO/plugins/git/bin/git tui forge

want inbox && cap inbox $theme inbox-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/inbox-tui549/herdr.sock \
  XDG_CONFIG_HOME=/tmp/inbox-tui549/xdg-config \
  XDG_STATE_HOME=/tmp/inbox-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/inbox-tui549/xdg-data \
  -- $REPO/plugins/inbox/bin/inbox tui

want usage && cap usage $theme usage-$theme.png --settle 25 -- \
  HERDR_SOCKET_PATH=/tmp/usage-tui549/herdr.sock \
  XDG_CONFIG_HOME=/tmp/usage-tui549/xdg-config \
  XDG_STATE_HOME=/tmp/usage-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/usage-tui549/xdg-data \
  HERDR_USAGE_CONVERSATIONS_ROOT=/tmp/conv-tui-state \
  HERDR_USAGE_CONVERSATIONS_STATE_DIR=/tmp/conv-tui-state \
  HERDR_USAGE_CONVERSATIONS_CONFIG_DIR=/tmp/conv-tui-xdg \
  -- $REPO/plugins/usage/bin/usage tui

want secrets && cap secrets $theme secrets-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/secrets-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/secrets-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/secrets-tui-config \
  -- $REPO/plugins/secrets/bin/secrets tui main

want artifacts && cap artifacts $theme artifacts-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/artifacts-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/artifacts-tui-state \
  -- $REPO/plugins/artifacts/bin/artifacts tui

want conversations && cap conversations $theme conversations-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/conv-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/conv-tui-state \
  -- $REPO/plugins/conversations/bin/conversations tui

want controls && cap controls $theme controls-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/controls/herdr.sock \
  -- $REPO/plugins/controls/bin/controls tui

want machines && cap machines $theme machines-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/controls/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/machines-tui-state \
  HERDR_BIN_PATH=$MHERDR \
  -- $REPO/plugins/machines/bin/machines tui main

want mcp && cap mcp $theme mcp-$theme.png --settle 20 -- \
  $REPO/plugins/mcp/bin/mcp tui

want projects && cap projects $theme projects-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/projects/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/projects-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/projects-tui-config \
  -- $REPO/plugins/projects/bin/projects tui main

want projects-scripts && cap projects-scripts $theme projects-scripts-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/projects/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/projects-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/projects-tui-config \
  -- $REPO/plugins/projects/bin/projects tui-scripts main

want automations && cap automations $theme automations-$theme.png --settle 20 -- \
  HERDR_PLUGIN_STATE_DIR=/tmp/auto-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/auto-tui-config \
  -- $REPO/plugins/automations/bin/automations tui main

want checkpoints && cap checkpoints $theme checkpoints-$theme.png --settle 20 -- \
  HERDR_PLUGIN_STATE_DIR=/tmp/ckpt-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/ckpt-tui-config \
  -- $REPO/plugins/checkpoints/bin/checkpoints tui main

want handoff && cap handoff $theme handoff-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/handoff-tui549/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/handoff-tui-state \
  -- $REPO/plugins/handoff/bin/handoff tui

want textgen && cap textgen $theme textgen-$theme.png --settle 20 -- \
  HERDR_SOCKET_PATH=/tmp/textgen-tui-xdg/config/herdr/sessions/evidence/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/textgen-tui-xdg/state \
  -- $REPO/plugins/textgen/bin/textgen tui

done
echo "ALL DONE"
