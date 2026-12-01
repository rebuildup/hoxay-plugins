#!/usr/bin/env bash
# herdr-isolated.sh — run a command against an isolated herdr session.
#
# Real-herdr verification must never reach the user's live session
# (AGENTS.md §4). This wrapper makes the safe path the default:
# it strips every ambient HERDR_* variable, pins XDG dirs and
# HERDR_SOCKET_PATH under a dedicated root, and refuses to run if the
# resolved socket would live outside that root.
#
# Usage:
#   scripts/herdr-isolated.sh <session-name> [--root DIR] -- <cmd> [args...]
#   scripts/herdr-isolated.sh <session-name> --print-env
#
# Environment:
#   HERDR_ISO_ROOT   default isolation root (default: /tmp/herdr-iso-<session>)
#
# Notes:
#   - The isolation root must be empty of a *live* herdr server; start one
#     first, e.g.:
#       scripts/herdr-isolated.sh rc1 -- herdr --session rc1 server
#   - On machines where `herdr` resolves through a mise shim, an isolated
#     XDG root can lose mise tool trust. Call the resolved binary directly
#     (e.g. `mise which herdr` or ~/.local/share/mise/installs/.../herdr)
#     or run `mise trust` once under the isolated env.
set -euo pipefail

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed 's/^# \{0,1\}//' | head -n -1
  exit "${1:-0}"
}

[ $# -ge 1 ] || usage 1
SESSION="$1"; shift

case "$SESSION" in
  ''|*/*|*..*|*[!A-Za-z0-9._-]*) echo "herdr-isolated: invalid session name: '$SESSION'" >&2; exit 2;;
esac

ROOT="${HERDR_ISO_ROOT:-/tmp/herdr-iso-$SESSION}"
if [ "${1:-}" = "--root" ]; then
  [ $# -ge 2 ] || { echo "herdr-isolated: --root requires a directory" >&2; exit 2; }
  ROOT="$2"; shift 2
fi
mkdir -p "$ROOT"
ROOT="$(cd "$ROOT" && pwd)"
mkdir -p "$ROOT/xdg-config" "$ROOT/xdg-state" "$ROOT/xdg-data"

SOCKET="$ROOT/xdg-config/herdr/sessions/$SESSION/herdr.sock"

if [ "${1:-}" = "--print-env" ]; then
  cat <<ENV
HERDR_ISO_SESSION=$SESSION
XDG_CONFIG_HOME=$ROOT/xdg-config
XDG_STATE_HOME=$ROOT/xdg-state
XDG_DATA_HOME=$ROOT/xdg-data
HERDR_CONFIG_PATH=$ROOT/config.toml
HERDR_SOCKET_PATH=$SOCKET
ENV
  exit 0
fi

[ "${1:-}" = "--" ] && shift
[ $# -ge 1 ] || usage 1

# Fail fast if the socket would escape the isolation root (defense in
# depth — the assignments below already pin it, this guards future edits).
case "$SOCKET" in
  "$ROOT"/*) ;;
  *) echo "herdr-isolated: socket escapes root: $SOCKET" >&2; exit 1;;
esac

# Strip every ambient HERDR_* variable, then re-add only the pins.
for var in $(compgen -e HERDR_ 2>/dev/null || env | sed -n 's/^\(HERDR_[A-Za-z0-9_]*\)=.*/\1/p'); do
  unset "$var"
done

export XDG_CONFIG_HOME="$ROOT/xdg-config"
export XDG_STATE_HOME="$ROOT/xdg-state"
export XDG_DATA_HOME="$ROOT/xdg-data"
export HERDR_CONFIG_PATH="$ROOT/config.toml"
export HERDR_SOCKET_PATH="$SOCKET"

exec "$@"
