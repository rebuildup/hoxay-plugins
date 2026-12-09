#!/bin/bash
# Real-pixel capture batch: all TUI surfaces x dark/light themes.
#
# Requires (see README.md):
#   CAP_PY  - python with pyte + pyobjc-framework-Quartz
#   REPO    - hoxay-plugins checkout containing plugins/*/bin payloads
#             (default: git toplevel of this script's repo)
#   fixtures under /tmp (see README.md "Fixtures")
#
# Geometry: every capture asserts the PTY cell grid recorded in
# anchors.json ("realpixels", default 120x36); surfaces with a
# "split" entry also get a second capture at that grid as
# <name>-split-<theme>.png. XDG_CONFIG_HOME is pinned per surface
# ("xdg_config_home") so HERDR_SESSION resolution can never collide
# with the Ghostty profile dirs (#549 R3-01).
#
# Usage: CAP_PY=/path/to/python REPO=/path/to/checkout ./run-all.sh [surface ...]
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="${REPO:-$(cd "$HERE/../../../.." && pwd)}"
OUT=$REPO/docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels
CAP=$HERE/cap.py
PY="${CAP_PY:-python3}"
GHSTUB=$REPO/spikes/git-tui/stub
HERDR_BIN="${HERDR_BIN:-$HOME/.local/share/mise/installs/herdr/0.9.5/herdr}"
MHERDR=$REPO/spikes/machines-tui/herdr
ANCHORS=$HERE/anchors.json

# Optional surface filter: ./run-all.sh git usage ...
ONLY="${@:-}"
want() { [ -z "$ONLY" ] || [[ " $ONLY " == *" $1 "* ]]; }

# grid <surface> <field> -> "COLSxROWS" (realpixels default 120x36)
grid() {
  "$PY" - "$ANCHORS" "$1" "$2" <<'PYEOF'
import json, sys
d = json.load(open(sys.argv[1]))
e = d.get(sys.argv[2], {})
g = e.get(sys.argv[3]) or e.get("realpixels") or {"cols": 120, "rows": 36}
print(f"{g['cols']}x{g['rows']}")
PYEOF
}
xdg() { # xdg <surface> -> XDG_CONFIG_HOME value or empty
  "$PY" - "$ANCHORS" "$1" <<'PYEOF'
import json, sys
print(json.load(open(sys.argv[1])).get(sys.argv[2], {}).get("xdg_config_home", ""))
PYEOF
}

cap() { # name theme outfile --settle N --cwd D --cols C --rows R env... -- argv...
  local name=$1 theme=$2 out=$3; shift 3
  echo "=== $name $theme"
  "$PY" "$CAP" "$name-$theme" "$theme" "$OUT/$out" --meta "$OUT" "$@" \
    || echo "FAIL $name $theme"
}

cap_surface() { # surface theme suffix settle cwd env... -- argv...
  local s=$1 theme=$2 suffix=$3 settle=$4 cwd=$5; shift 5
  local g; g=$(grid "$s" realpixels)
  local cols=${g%x*} rows=${g#*x}
  local xdgv; xdgv=$(xdg "$s")
  local envargs=()
  [ -n "$xdgv" ] && envargs+=("XDG_CONFIG_HOME=$xdgv")
  if [ "$suffix" = "split" ]; then
    g=$(grid "$s" split); cols=${g%x*}; rows=${g#*x}
  fi
  local out name
  if [ "$suffix" = "wide" ]; then
    out="$s-$theme.png"; name="$s-$theme"
  else
    out="$s-$suffix-$theme.png"; name="$s-$suffix-$theme"
  fi
  echo "=== $name"
  "$PY" "$CAP" "$name" "$theme" "$OUT/$out" --meta "$OUT" \
    --surface "$s" --settle "$settle" \
    ${cwd:+--cwd "$cwd"} --cols "$cols" --rows "$rows" \
    ${envargs[@]+"${envargs[@]}"} "$@" || echo "FAIL $name"
}

for theme in dark light; do

want git && cap_surface git $theme wide 20 /tmp/git-tui-repo -- \
  $REPO/plugins/git/bin/git tui --cwd /tmp/git-tui-repo
want git && cap_surface git $theme split 20 /tmp/git-tui-repo -- \
  $REPO/plugins/git/bin/git tui --cwd /tmp/git-tui-repo

want git-forge && cap_surface git-forge $theme wide 20 $REPO \
  PATH=$GHSTUB:\$PATH \
  HERDR_SOCKET_PATH=/tmp/git-forge-tui549/herdr.sock \
  HERDR_BIN_PATH=$HERDR_BIN \
  HERDR_TUI_PANE_ID=w1:p1 \
  -- $REPO/plugins/git/bin/git tui forge

want inbox && cap_surface inbox $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/inbox-tui549/herdr.sock \
  XDG_STATE_HOME=/tmp/inbox-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/inbox-tui549/xdg-data \
  -- $REPO/plugins/inbox/bin/inbox tui
want inbox && cap_surface inbox $theme split 20 ""\
  HERDR_SOCKET_PATH=/tmp/inbox-tui549/herdr.sock \
  XDG_STATE_HOME=/tmp/inbox-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/inbox-tui549/xdg-data \
  -- $REPO/plugins/inbox/bin/inbox tui

want usage && cap_surface usage $theme wide 25 ""\
  HERDR_SOCKET_PATH=/tmp/usage-tui549/herdr.sock \
  XDG_STATE_HOME=/tmp/usage-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/usage-tui549/xdg-data \
  HERDR_USAGE_CONVERSATIONS_ROOT=$REPO/plugins/conversations \
  HERDR_USAGE_CONVERSATIONS_STATE_DIR=/tmp/conv-tui-state \
  HERDR_USAGE_CONVERSATIONS_CONFIG_DIR=/tmp/conv-tui-xdg \
  -- $REPO/plugins/usage/bin/usage tui
want usage && cap_surface usage $theme split 25 ""\
  HERDR_SOCKET_PATH=/tmp/usage-tui549/herdr.sock \
  XDG_STATE_HOME=/tmp/usage-tui549/xdg-state \
  XDG_DATA_HOME=/tmp/usage-tui549/xdg-data \
  HERDR_USAGE_CONVERSATIONS_ROOT=$REPO/plugins/conversations \
  HERDR_USAGE_CONVERSATIONS_STATE_DIR=/tmp/conv-tui-state \
  HERDR_USAGE_CONVERSATIONS_CONFIG_DIR=/tmp/conv-tui-xdg \
  -- $REPO/plugins/usage/bin/usage tui

want secrets && cap_surface secrets $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/secrets-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/secrets-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/secrets-tui-config \
  -- $REPO/plugins/secrets/bin/secrets tui main

want artifacts && cap_surface artifacts $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/artifacts-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/artifacts-tui-state \
  -- $REPO/plugins/artifacts/bin/artifacts tui

want conversations && cap_surface conversations $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/conv-tui-xdg/herdr/sessions/iso549/herdr.sock \
  HERDR_SESSION=iso549 \
  HERDR_PLUGIN_STATE_DIR=/tmp/conv-tui-state \
  -- $REPO/plugins/conversations/bin/conversations tui

want controls && cap_surface controls $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/controls/herdr.sock \
  -- $REPO/plugins/controls/bin/controls tui

want machines && cap_surface machines $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/controls/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/machines-tui-state \
  HERDR_BIN_PATH=$MHERDR \
  -- $REPO/plugins/machines/bin/machines tui main

want mcp && cap_surface mcp $theme wide 20 ""\
  -- $REPO/plugins/mcp/bin/mcp tui

want projects && cap_surface projects $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/projects/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/projects-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/projects-tui-config \
  -- $REPO/plugins/projects/bin/projects tui main

want projects-scripts && cap_surface projects-scripts $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/herdr-iso-tui549/projects/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/projects-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/projects-tui-config \
  -- $REPO/plugins/projects/bin/projects tui-scripts main

want automations && cap_surface automations $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/auto-tui549/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/auto-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/auto-tui-config \
  -- $REPO/plugins/automations/bin/automations tui main

want checkpoints && cap_surface checkpoints $theme wide 20 ""\
  HERDR_PLUGIN_STATE_DIR=/tmp/ckpt-tui-state \
  HERDR_PLUGIN_CONFIG_DIR=/tmp/ckpt-tui-config \
  -- $REPO/plugins/checkpoints/bin/checkpoints tui main

want handoff && cap_surface handoff $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/handoff-tui549/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/handoff-tui-state \
  -- $REPO/plugins/handoff/bin/handoff tui

want textgen && cap_surface textgen $theme wide 20 ""\
  HERDR_SOCKET_PATH=/tmp/textgen-tui-xdg/config/herdr/sessions/evidence/herdr.sock \
  HERDR_PLUGIN_STATE_DIR=/tmp/textgen-tui-xdg/state \
  -- $REPO/plugins/textgen/bin/textgen tui

done
echo "ALL DONE"
