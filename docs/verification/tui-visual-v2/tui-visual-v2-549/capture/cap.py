#!/usr/bin/env python3
"""Validated real-pixel TUI capture via dedicated Ghostty instances.

Launches `open --env XDG_CONFIG_HOME=<profile> -na Ghostty.app
--args -e <runner>` (one OS process per capture), where the runner
`exec`s ptylog.py so the TUI runs under a PTY whose output is teed
unbuffered to a typescript for validation. The window is discovered by
`kCGWindowOwnerPID` (the user's own Ghostty windows are never
touched), geometry is read back from the child PTY via TIOCGWINSZ,
and the PNG is only written after every check passes:

  * the ghostty process and its window exist and belong to this
    capture (window ownership)
  * the TUI child process is alive under the ghostty pid
    (child identity/liveness)
  * the recorded stream entered the alternate screen
  * every anchor substring is present in the replayed screen text
    (ready-state / fixture-specific screen anchors)
  * no startup-error pattern is present (command not found, shell
    errors, missing interpreter, ...)
  * the whole sequence finishes inside --settle/--timeout; any
    failure exits non-zero and writes NO png

Usage:
  cap.py <name> <theme:dark|light> <out.png>
         [--settle SEC] [--timeout SEC] [--cwd DIR]
         [--cols N] [--rows N]
         [--surface KEY] [--anchor STR ...] [--forbid STR ...]
         [--send-wait SEC] [--send ESCAPED ...] [--send-anchor STR ...]
         [--meta DIR] -- env KEY=VAL ... -- argv...

`--send` injects keystrokes into the TUI child's PTY after the
ready-state anchors pass (ESCAPED uses python escapes: \r, \x1b, \t).
Each `--send` may be preceded by `--send-wait SEC` for the settle time
after that keystroke (default 0.6s). `--send-anchor` lists the
data-bearing anchors that must hold on the FINAL screen before the
screenshot is written; scenario captures must pass at least one.

When --cols/--rows are given, cap.py resizes the actual Ghostty
window until the OUTER PTY winsize (the window-side PTY ptylog.py
runs on) equals the requested grid, then asserts outer == child ==
requested. The screenshot therefore shows the real resized viewport,
not a large window with a pinned child grid.

Anchors/forbidden patterns default to anchors.json next to this
script, keyed by surface name (derived from <name> by stripping a
trailing -dark/-light, or given explicitly via --surface).

Interpreter needs: pyte + pyobjc-framework-Quartz (see README.md).
"""
import fcntl
import json
import os
import re
import shlex
import signal
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

import pyte
import Quartz

GHOSTTY = "/Applications/Ghostty.app"
HERE = Path(__file__).resolve().parent
ANCHORS_JSON = HERE / "anchors.json"
RUNNERS = Path("/tmp/tui-capture/runners")
WORK = Path("/tmp/tui-capture/work")
GHOSTTY_XDG = {"dark": "/tmp/ghostty-xdg", "light": "/tmp/ghostty-xdg-light"}
GHOSTTY_STATE = {
    "dark": "/tmp/ghostty-xdg-state",
    "light": "/tmp/ghostty-xdg-light-state",
}

# Shell/startup failure signatures that must never appear in a
# "successful TUI" capture. Conservative: only patterns a healthy
# TUI cannot legitimately produce.
FORBIDDEN_DEFAULT = [
    "command not found",
    "syntax error",
    "exec format error",
    "bad interpreter",
    "No such file or directory",
    "zsh: ",
    "bash: line",
    "dquote>",
    # Populated-scenario failure surfaces (#549 R3-01): a capture that
    # shows any of these is an error screen, not the fixture state.
    "session_unreachable",
    "list failed",
    "failed to load",
]

_ALT_MODE_RE = re.compile(rb"\x1b\[\?(4[78]|104[789])([hl])")


class CaptureError(Exception):
    pass


def sh(cmd):
    return subprocess.run(cmd, capture_output=True, text=True)


def ghostty_pid_for(runner):
    out = sh(["pgrep", "-f", f"ghostty -e {runner}"]).stdout.split()
    return int(out[0]) if out else None


def descendants(root_pid):
    """All descendant pids of root_pid via one ps snapshot."""
    out = sh(["ps", "-Ao", "pid=,ppid="]).stdout
    children = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 2:
            children.setdefault(int(parts[1]), []).append(int(parts[0]))
    seen, stack = set(), [root_pid]
    while stack:
        p = stack.pop()
        for c in children.get(p, []):
            if c not in seen:
                seen.add(c)
                stack.append(c)
    return seen


def find_tui_child(ghostty_pid, binary):
    """Descendant of ghostty_pid whose argv starts with `binary`."""
    cands = descendants(ghostty_pid)
    if not cands:
        return None
    out = sh(["ps", "-o", "pid=,args=", "-p", ",".join(map(str, cands))]).stdout
    for line in out.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and parts[1].startswith(binary):
            return int(parts[0])
    return None


def find_window(pid):
    for w in Quartz.CGWindowListCopyWindowInfo(
        Quartz.kCGWindowListOptionAll, Quartz.kCGNullWindowID
    ):
        if (
            w.get("kCGWindowOwnerPID") == pid
            and w.get("kCGWindowLayer") == 0
            and w.get("kCGWindowName")
        ):
            return w
    return None


def tty_of(pid):
    tty = sh(["ps", "-o", "tty=", "-p", str(pid)]).stdout.strip()
    return tty if tty and tty != "??" else None


def tty_winsize(pid):
    """(rows, cols) of the PTY the process is attached to."""
    tty = tty_of(pid)
    if not tty:
        return None
    try:
        fd = os.open(f"/dev/{tty}", os.O_RDONLY | os.O_NOCTTY | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        ws = fcntl.ioctl(fd, termios.TIOCGWINSZ, struct.pack("4H", 0, 0, 0, 0))
        rows, cols = struct.unpack("2H", ws[:4])
        return (rows, cols) if rows and cols else None
    finally:
        os.close(fd)


# Keystroke channel: a per-capture fifo that ptylog.py forwards into
# the child PTY master. (TIOCSTI is denied on the child tty and a
# plain write to /dev/ttysN lands on the output side.)
_INJ_FD = None
_INJ_PATH = None


def inject_keys(_pid, data: bytes):
    """Queue bytes for the child's PTY input via the inject fifo."""
    global _INJ_FD
    if not _INJ_PATH:
        raise CaptureError("no inject fifo for this capture")
    if _INJ_FD is None:
        # Blocks until ptylog.py has opened its O_RDWR end — by inject
        # time the child is ready, so the reader already exists.
        _INJ_FD = os.open(_INJ_PATH, os.O_WRONLY)
    os.write(_INJ_FD, data)


def find_runner_pid(ghostty_pid):
    """The ptylog.py descendant of ghostty_pid — it owns the OUTER
    PTY (the window-side winsize)."""
    cands = descendants(ghostty_pid)
    if not cands:
        return None
    out = sh(["ps", "-o", "pid=,args=", "-p", ",".join(map(str, cands))]).stdout
    for line in out.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and "ptylog.py" in parts[1]:
            return int(parts[0])
    return None


def window_pixel_size(win):
    b = win.get("kCGWindowBounds") or {}
    w, h = b.get("Width"), b.get("Height")
    return (float(w), float(h)) if w and h else (None, None)


def resize_ghostty_window(pid, win, want_cols, want_rows):
    """Resize the capture's Ghostty window until the OUTER PTY
    winsize equals (want_rows, want_cols). Iterates because the
    cell pixel size and window chrome are not known a priori; each
    step corrects by the measured cell ratio. Returns the final
    outer (rows, cols)."""
    runner = find_runner_pid(pid)
    if not runner:
        raise CaptureError("ptylog.py runner not found under ghostty pid")
    w_px, h_px = window_pixel_size(win)
    if not w_px or not h_px:
        raise CaptureError("window bounds unavailable")
    outer = tty_winsize(runner)
    if not outer:
        raise CaptureError("outer PTY winsize unavailable")
    for _ in range(15):
        cur_r, cur_c = outer
        if (cur_r, cur_c) == (want_rows, want_cols):
            return outer
        # Estimate px/cell from the CURRENT grid; chrome is absorbed
        # into the row estimate and corrected by iteration.
        cell_w = max(w_px / max(cur_c, 1), 1.0)
        cell_h = max(h_px / max(cur_r, 1), 1.0)
        new_w = max(200.0, w_px + (want_cols - cur_c) * cell_w)
        new_h = max(120.0, h_px + (want_rows - cur_r) * cell_h)
        r = sh(["osascript", "-e",
                'tell application "System Events" to tell '
                f'(first process whose unix id is {pid}) to '
                f'set size of window 1 to {{{int(new_w)}, {int(new_h)}}}'])
        if r.returncode != 0:
            raise CaptureError(f"window resize failed: {r.stderr.strip()}")
        time.sleep(0.4)
        w_px, h_px = new_w, new_h
        outer = tty_winsize(runner)
        if not outer:
            raise CaptureError("outer PTY winsize lost during resize")
    raise CaptureError(
        f"could not resize window to {want_cols}x{want_rows}: "
        f"outer winsize stuck at {outer[1]}x{outer[0]}")


def replay_screen(ts_path, cols, rows):
    """Replay the typescript through pyte; return screen or None."""
    try:
        data = Path(ts_path).read_bytes()
    except OSError:
        return None
    if not data:
        return None
    screen = pyte.Screen(cols, rows)
    stream = pyte.Stream(screen)
    try:
        stream.feed(data.decode("utf-8", errors="replace"))
    except Exception:
        return None
    return screen


def screen_text(screen):
    return "\n".join(screen.display)


def alt_screen_active(data: bytes) -> bool:
    """True when the LAST alt-screen mode change in `data` is an enter."""
    last = None
    for m in _ALT_MODE_RE.finditer(data):
        last = m
    return last is not None and last.group(2) == b"h"


def load_anchors(surface, cols=None, rows=None):
    anchors, forbids = [], list(FORBIDDEN_DEFAULT)
    if ANCHORS_JSON.exists():
        entry = json.loads(ANCHORS_JSON.read_text()).get(surface, {})
        # Per-grid anchors: `anchors_split` applies when the requested
        # grid equals the entry's `split` grid (narrow layouts drop
        # wide-only bands, e.g. usage coverage text needs >=72 cols).
        split = entry.get("split") or {}
        if (
            cols is not None
            and entry.get("anchors_split")
            and split.get("cols") == cols
            and split.get("rows") == rows
        ):
            anchors = list(entry["anchors_split"])
        else:
            anchors = list(entry.get("anchors", []))
        forbids += list(entry.get("forbid", []))
    return anchors, forbids


def parse_args(argv):
    settle, timeout, cwd = 8.0, 90.0, None
    anchors, forbids, surface, meta_dir = [], [], None, None
    send_anchors = []
    sends = []
    next_wait = 0.6
    want_cols = want_rows = None
    rest = list(argv)
    while rest:
        a = rest[0]
        if a == "--":
            # env/argv separator — stop option parsing, keep the marker
            break
        if a == "--settle":
            settle = float(rest[1]); rest = rest[2:]
        elif a == "--timeout":
            timeout = float(rest[1]); rest = rest[2:]
        elif a == "--cwd":
            cwd = rest[1]; rest = rest[2:]
        elif a == "--cols":
            want_cols = int(rest[1]); rest = rest[2:]
        elif a == "--rows":
            want_rows = int(rest[1]); rest = rest[2:]
        elif a == "--anchor":
            anchors.append(rest[1]); rest = rest[2:]
        elif a == "--forbid":
            forbids.append(rest[1]); rest = rest[2:]
        elif a == "--surface":
            surface = rest[1]; rest = rest[2:]
        elif a == "--meta":
            meta_dir = Path(rest[1]); rest = rest[2:]
        elif a == "--send-wait":
            next_wait = float(rest[1]); rest = rest[2:]
        elif a == "--send":
            raw = rest[1]
            try:
                text = raw.encode().decode("unicode_escape")
            except Exception:
                text = raw
            sends.append((text, next_wait))
            next_wait = 0.6
            rest = rest[2:]
        elif a == "--send-anchor":
            send_anchors.append(rest[1]); rest = rest[2:]
        else:
            break
    return (settle, timeout, cwd, anchors, forbids, surface, meta_dir,
            rest, want_cols, want_rows, sends, send_anchors)


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    name, theme, out = sys.argv[1], sys.argv[2], sys.argv[3]
    (settle, timeout, cwd, anchors, forbids, surface, meta_dir, rest,
     want_cols, want_rows, sends, send_anchors) = parse_args(
        sys.argv[4:]
    )
    if sends and not send_anchors:
        sys.exit("--send requires at least one --send-anchor")
    if "--" in rest:
        i = rest.index("--")
        env_tokens, argv = rest[:i], rest[i + 1 :]
    else:
        env_tokens, argv = rest, []
    if not argv:
        sys.exit("no command")
    binary = argv[0]

    key = surface or re.sub(r"-(dark|light)$", "", name)
    a2, f2 = load_anchors(key, want_cols, want_rows)
    anchors += a2
    forbids += f2
    if not anchors:
        sys.exit(f"no anchors for surface {key!r}; pass --anchor")

    RUNNERS.mkdir(parents=True, exist_ok=True)
    WORK.mkdir(parents=True, exist_ok=True)
    stem = f"{name}-{int(time.time())}"
    runner = RUNNERS / f"{stem}.sh"
    ts_path = WORK / f"{stem}.typescript"
    exit_path = WORK / f"{stem}.exit"
    inj_path = WORK / f"{stem}.inject"
    try:
        os.mkfifo(inj_path)
    except FileExistsError:
        pass
    global _INJ_PATH
    _INJ_PATH = str(inj_path)
    env = {}
    for t in env_tokens:
        k, v = t.split("=", 1)
        env[k] = v

    lines = ["#!/bin/bash", "set -u"]
    # Scrub ambient HERDR_* so the capture child's target resolution
    # depends only on the explicit env tokens below — never on the
    # operator's live herdr session or the emulator profile (#549 R3).
    herdr_vars = sorted(k for k in os.environ if k.startswith("HERDR_"))
    if herdr_vars:
        lines.append("unset " + " ".join(shlex.quote(k) for k in herdr_vars))
    if cwd:
        lines.append(f"cd {shlex.quote(cwd)}")
    lines += [
        "export TERM=xterm-256color",
        # COLORFGBG carries a literal ';' — it MUST stay quoted or the
        # shell splits it into a bogus `0` command (#549 R2 evidence bug).
        "export COLORFGBG='" + ("0;0" if theme == "dark" else "0;15") + "'",
    ]
    for k, v in env.items():
        if "$" in v or "`" in v:
            # Values with shell expansions (e.g. PATH=$DIR:$PATH) must be
            # emitted raw so the runner shell expands them.
            lines.append(f"export {k}={v}")
        else:
            lines.append(f"export {k}={shlex.quote(v)}")
    if want_cols and want_rows:
        # Pin the child PTY grid so the TUI lays out at the asserted
        # geometry regardless of the emulator window's pixel size.
        lines.append(f"export PTYLOG_COLS={want_cols}")
        lines.append(f"export PTYLOG_ROWS={want_rows}")
    lines.append(f"export PTYLOG_INJECT={shlex.quote(str(inj_path))}")
    cmd = " ".join(shlex.quote(a) for a in argv)
    # ptylog.py tees the child's PTY output to our stdout AND to the
    # typescript unbuffered, propagates winsize, and writes the exit
    # status — `script` block-buffers its log and was unusable for
    # live validation.
    lines += [
        "exec "
        + shlex.quote(sys.executable)
        + " "
        + shlex.quote(str(HERE / "ptylog.py"))
        + " "
        + shlex.quote(str(ts_path))
        + " "
        + shlex.quote(str(exit_path))
        + " -- "
        + cmd,
        "",
    ]
    runner.write_text("\n".join(lines))
    runner.chmod(0o755)

    state = GHOSTTY_STATE[theme]
    Path(state).mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "open",
            "--env", f"XDG_CONFIG_HOME={GHOSTTY_XDG[theme]}",
            "--env", f"XDG_STATE_HOME={state}",
            "--env", f"XDG_DATA_HOME={state}",
            "-na", GHOSTTY,
            "--args", "-e", str(runner),
        ],
        check=True,
    )

    deadline = time.time() + timeout
    pid = win = child = None
    cols = rows = None
    missing, bad = list(anchors), []
    try:
        # Phase 1: ghostty process + window ownership.
        while time.time() < deadline:
            pid = ghostty_pid_for(str(runner))
            if pid:
                win = find_window(pid)
                if win:
                    break
            time.sleep(0.25)
        if not pid or not win:
            raise CaptureError("ghostty process/window not found")

        # Phase 2: ready-state validation loop (--settle bounds how long
        # we wait for the anchors; --timeout bounds the whole capture).
        ready_deadline = min(deadline, time.time() + settle)
        while time.time() < ready_deadline:
            if exit_path.exists():
                rc = exit_path.read_text().strip()
                raise CaptureError(f"child exited early, status={rc}")
            child = find_tui_child(pid, binary)
            size = tty_winsize(child) if child else None
            if size:
                rows, cols = size
                data = Path(ts_path).read_bytes() if ts_path.exists() else b""
                screen = replay_screen(ts_path, cols, rows)
                if screen is not None and data:
                    text = screen_text(screen)
                    bad = [f for f in forbids if f in text]
                    if bad:
                        raise CaptureError(f"forbidden text on screen: {bad}")
                    if alt_screen_active(data):
                        missing = [a for a in anchors if a not in text]
                        if not missing:
                            break
            time.sleep(0.5)
        if missing or bad or not (rows and cols):
            raise CaptureError(
                f"ready timeout: missing={missing} forbidden={bad} "
                f"child={child} grid={cols}x{rows}"
            )
        if want_cols and want_rows and (cols != want_cols or rows != want_rows):
            raise CaptureError(
                f"grid mismatch: want {want_cols}x{want_rows}, got {cols}x{rows}"
            )

        outer_size = None
        if want_cols and want_rows:
            # Resize the REAL Ghostty window so the outer PTY winsize
            # equals the requested grid — the screenshot then shows an
            # honestly resized viewport, not a pinned child inside a
            # large window (#549 R4).
            outer_size = resize_ghostty_window(pid, win, want_cols, want_rows)
            time.sleep(0.5)
            outer_size = tty_winsize(find_runner_pid(pid))
            child_size = tty_winsize(child)
            if outer_size != (want_rows, want_cols):
                raise CaptureError(
                    f"outer/inner winsize mismatch after resize: "
                    f"outer={outer_size} child={child_size} "
                    f"want={(want_rows, want_cols)}"
                )
            if child_size != (want_rows, want_cols):
                raise CaptureError(
                    f"child winsize mismatch: child={child_size} "
                    f"want={(want_rows, want_cols)}"
                )

        # Scenario keystrokes: inject into the child PTY, then require
        # the final-state anchors before any pixel is written.
        for text, wait in sends:
            inject_keys(child, text.encode())
            time.sleep(wait)

        final_anchors = send_anchors or anchors
        if sends or want_cols:
            fdeadline = min(deadline, time.time() + settle + 5)
            fmiss = list(final_anchors)
            while time.time() < fdeadline:
                if exit_path.exists():
                    rc = exit_path.read_text().strip()
                    raise CaptureError(f"child exited early, status={rc}")
                size = tty_winsize(child)
                if size:
                    rows, cols = size
                    screen = replay_screen(ts_path, cols, rows)
                    if screen is not None:
                        text = screen_text(screen)
                        bad = [f for f in forbids if f in text]
                        if bad:
                            raise CaptureError(
                                f"forbidden text on screen: {bad}")
                        if alt_screen_active(
                                Path(ts_path).read_bytes()):
                            fmiss = [a for a in final_anchors
                                     if a not in text]
                            if not fmiss:
                                break
                time.sleep(0.4)
            if fmiss:
                raise CaptureError(
                    f"final-state anchors missing: {fmiss}")

        # Brief settle so the frame is stable, then capture OUR window.
        time.sleep(0.7)
        subprocess.run(
            ["screencapture", "-x", "-o", f"-l{win['kCGWindowNumber']}", out],
            check=True,
        )
        if meta_dir:
            meta_dir.mkdir(parents=True, exist_ok=True)
            (meta_dir / f"{name}.capture.json").write_text(
                json.dumps(
                    {
                        "name": name,
                        "theme": theme,
                        "surface": key,
                        "cols": cols,
                        "rows": rows,
                        "anchors": anchors,
                        "window_id": win["kCGWindowNumber"],
                        "ghostty_pid": pid,
                        "child_pid": child,
                        "typescript": str(ts_path),
                        "runner": str(runner),
                        "outer_winsize": list(outer_size) if outer_size else None,
                        "sends": [s for s, _ in sends],
                        "captured_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                    },
                    indent=1,
                )
                + "\n"
            )
        print(
            f"captured {out} win={win['kCGWindowNumber']} "
            f"pid={pid} child={child} grid={cols}x{rows}"
        )
    finally:
        global _INJ_FD
        if _INJ_FD is not None:
            try:
                os.close(_INJ_FD)
            except OSError:
                pass
            _INJ_FD = None
        _INJ_PATH = None
        if pid:
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
            time.sleep(0.5)
        subprocess.run(["pkill", "-f", str(runner)], check=False)


if __name__ == "__main__":
    main()
