#!/usr/bin/env bash
# herdr-isolated.sh — run a command against an isolated herdr session
# AND isolated harness config/auth roots.
#
# Real-herdr verification must never reach the user's live session or
# real harness profiles (AGENTS.md §4; program #503/#505 — the #491 RC
# polluted the real dotfiles-omp-groq profile because isolation was
# procedural, not enforced). This wrapper makes the safe path the
# default:
#
#   - strips every ambient HERDR_* variable, pins XDG dirs and
#     HERDR_SOCKET_PATH under a dedicated root, and refuses to run if
#     the resolved socket would live outside that root;
#   - pins every known harness config/auth root under
#     $ROOT/harness/ so harnesses cannot resolve their real profiles
#     (~/.codex, ~/.claude, ~/.pi, ~/.omp, opencode XDG stores);
#   - never copies credentials unless --seed-auth is passed explicitly.
#
# Usage:
#   scripts/herdr-isolated.sh <session-name> [--root DIR]
#                             [--no-harness-iso] [--seed-auth]
#                             -- <cmd> [args...]
#   scripts/herdr-isolated.sh <session-name> --print-env
#
# Environment:
#   HERDR_ISO_ROOT   default isolation root (default: /tmp/herdr-iso-<session>)
#
# Harness roots pinned under $ROOT/harness/ (unless --no-harness-iso):
#   CODEX_HOME            codex config + auth.json
#   CLAUDE_CONFIG_DIR     claude config + .credentials.json
#   PI_CODING_AGENT_DIR   pi/omp session storage + auth (default ~/.pi/agent,
#                         ~/.omp/agent)
#   PI_CONFIG_DIR         pi/omp config root — omp --profile resolves
#                         <PI_CONFIG_DIR>/profiles/<name>/agent, so this is
#                         the omp profile-root override (default ~/.omp)
#   opencode              already covered by the XDG_* pins above
#
# --seed-auth copies well-known auth material into the isolated roots
# (codex auth.json, claude .credentials.json, pi auth/models/settings,
# opencode auth.json + opencode.json). It never modifies the real
# stores — copies go one way, real → isolated. omp profiles are NOT
# seeded: they are launcher-managed per provider (dotfiles
# script/agent/omp.ts); run omp under the isolated PI_CONFIG_DIR with
# OMP_SKIP_SETUP=1 and provider env credentials instead.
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
HARNESS_ISO=1
SEED_AUTH=0
PRINT_ENV=0
while [ $# -gt 0 ]; do
  case "$1" in
    --root)           [ $# -ge 2 ] || { echo "herdr-isolated: --root requires a directory" >&2; exit 2; }; ROOT="$2"; shift 2;;
    --no-harness-iso) HARNESS_ISO=0; shift;;
    --seed-auth)      SEED_AUTH=1; shift;;
    --print-env)      PRINT_ENV=1; shift; break;;
    --)               shift; break;;
    -*)               echo "herdr-isolated: unknown flag: $1" >&2; exit 2;;
    *)                break;;
  esac
done

mkdir -p "$ROOT"
ROOT="$(cd "$ROOT" && pwd)"
mkdir -p "$ROOT/xdg-config" "$ROOT/xdg-state" "$ROOT/xdg-data"

SOCKET="$ROOT/xdg-config/herdr/sessions/$SESSION/herdr.sock"
H="$ROOT/harness"

print_env() {
  cat <<ENV
HERDR_ISO_SESSION=$SESSION
XDG_CONFIG_HOME=$ROOT/xdg-config
XDG_STATE_HOME=$ROOT/xdg-state
XDG_DATA_HOME=$ROOT/xdg-data
HERDR_CONFIG_PATH=$ROOT/config.toml
HERDR_SOCKET_PATH=$SOCKET
ENV
  if [ "$HARNESS_ISO" = 1 ]; then
    cat <<ENV
CODEX_HOME=$H/codex
CLAUDE_CONFIG_DIR=$H/claude
PI_CODING_AGENT_DIR=$H/pi-agent
PI_CONFIG_DIR=$H/pi-config
ENV
  fi
}

if [ "$PRINT_ENV" = 1 ]; then
  print_env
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

if [ "$HARNESS_ISO" = 1 ]; then
  export CODEX_HOME="$H/codex"
  export CLAUDE_CONFIG_DIR="$H/claude"
  export PI_CODING_AGENT_DIR="$H/pi-agent"
  export PI_CONFIG_DIR="$H/pi-config"
  mkdir -p "$CODEX_HOME" "$CLAUDE_CONFIG_DIR" "$PI_CODING_AGENT_DIR" "$PI_CONFIG_DIR"

  if [ "$SEED_AUTH" = 1 ]; then
    # Explicit opt-in only: copy real auth material INTO the isolated
    # roots. The real stores are never modified.
    [ -f "$HOME/.codex/auth.json" ] && cp "$HOME/.codex/auth.json" "$CODEX_HOME/auth.json" || true
    [ -f "$HOME/.claude/.credentials.json" ] && cp "$HOME/.claude/.credentials.json" "$CLAUDE_CONFIG_DIR/.credentials.json" || true
    for f in auth.json models.json settings.json; do
      [ -f "$HOME/.pi/agent/$f" ] && cp "$HOME/.pi/agent/$f" "$PI_CODING_AGENT_DIR/$f" || true
    done
    mkdir -p "$XDG_DATA_HOME/opencode" "$XDG_CONFIG_HOME/opencode"
    [ -f "$HOME/.local/share/opencode/auth.json" ] && cp "$HOME/.local/share/opencode/auth.json" "$XDG_DATA_HOME/opencode/auth.json" || true
    for f in opencode.json opencode.jsonc; do
      [ -f "$HOME/.config/opencode/$f" ] && cp "$HOME/.config/opencode/$f" "$XDG_CONFIG_HOME/opencode/$f" || true
    done
  fi
fi

exec "$@"
