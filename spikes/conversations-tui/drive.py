#!/usr/bin/env python3
"""PTY driver for the rebuildup.conversations native TUI (Issue #293 visual evidence).

Spawns `plugins/conversations/bin/conversations tui` under a real PTY,
sends keystrokes, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by CONV_TUI_SOCKET so
the TUI targets the isolated verification session (never the live one).
XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_DATA_HOME pass through unchanged so
the caller pins the isolated herdr/plugin dirs; HERDR_PLUGIN_STATE_DIR
may be set to point the plugin state at a seeded fixture copy.

Usage:
  CONV_TUI_SOCKET=/path/to/herdr.sock \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/conversations-tui/drive.py [scenario]

Requires pyte (`python3 -m venv /tmp/pyte-venv && /tmp/pyte-venv/bin/pip
install pyte`).
"""
import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time

import pyte

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
BIN = os.environ.get(
    "CONV_TUI_BIN", os.path.join(REPO, "plugins", "conversations", "bin", "conversations")
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("CONV_TUI_SOCKET")
    if not socket_path:
        sys.exit("CONV_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    # Plugin state/config dirs may be pinned to a seeded fixture; they
    # are HERDR_* vars but must survive the ambient scrub.
    for var in ("HERDR_PLUGIN_STATE_DIR", "HERDR_PLUGIN_CONFIG_DIR"):
        if os.environ.get(var):
            env[var] = os.environ[var]
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name, cols=COLS, rows=ROWS):
        self.name = name
        self.cols, self.rows = cols, rows
        self.master, slave = pty.openpty()
        self.set_size(cols, rows)
        self.proc = subprocess.Popen(
            [BIN, "tui"], stdin=slave, stdout=slave, stderr=slave,
            env=child_env(), close_fds=True,
        )
        os.close(slave)
        self.screen = pyte.Screen(cols, rows)
        self.stream = pyte.Stream(self.screen)
        self.raw = bytearray()
        self.typefile = open(os.path.join(EV, f"{name}.typescript"), "wb")

    def set_size(self, cols, rows):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        # Keep the pyte viewport in sync so snapshots reflect the real
        # terminal size (ratatui repaints fully on resize).
        self.cols, self.rows = cols, rows
        self.screen = pyte.Screen(cols, rows)
        self.stream = pyte.Stream(self.screen)

    def pump(self, duration=0.25):
        end = time.time() + duration
        while time.time() < end:
            r, _, _ = select.select([self.master], [], [], max(0, end - time.time()))
            if not r:
                break
            try:
                data = os.read(self.master, 65536)
            except OSError:
                break
            if not data:
                break
            self.raw += data
            self.typefile.write(data)
            self.typefile.flush()
            self.stream.feed(data.decode("utf-8", errors="replace"))

    def send(self, s, settle=0.25):
        os.write(self.master, s.encode())
        self.pump(settle)

    def mouse(self, button, col, row, settle=0.25):
        """SGR mouse event: button 0=left press, 64/65=wheel up/down.
        A left click is press+release; wheel events have no release."""
        self.send(f"\x1b[<{button};{col};{row}M", settle)
        if button == 0:
            self.send(f"\x1b[<{button};{col};{row}m", settle)

    def display_lines(self):
        # pyte's Screen.display crashes on wide-char trailing cells; build
        # lines from buffer cells directly.
        lines = []
        for y in range(self.screen.lines):
            row = self.screen.buffer[y]
            parts = []
            for x in range(self.screen.columns):
                data = row[x].data
                if data:
                    parts.append(data)
            lines.append("".join(parts).rstrip())
        return lines

    def snap(self, label):
        out = os.path.join(EV, f"{self.name}-{label}.txt")
        lines = self.display_lines()
        marked = []
        for y in range(self.screen.lines):
            row = self.screen.buffer[y]
            if any(row[x].bg not in ("default", None) for x in range(self.screen.columns)):
                marked.append(y)
        with open(out, "w") as f:
            f.write(
                f"# scenario={self.name} step={label} "
                f"size={self.screen.columns}x{self.screen.lines} bg_rows={marked}\n"
            )
            for line in lines:
                f.write(line + "\n")
        print(f"--- {self.name}/{label} (bg_rows={marked}) ---")
        for line in lines:
            print(line)

    def quit(self, settle=0.4):
        if self.proc.poll() is None:
            try:
                self.send("q", settle)
            except OSError:
                pass
        try:
            self.proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        self.typefile.close()
        print(f"exit status: {self.proc.poll()}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # tui-surfaces/v1: docked primary+context panels, Tab focus,
        # context scroll on the events surface, expanded detail, and
        # modal overlays over the suspended sessions panels.
        s = Session("main")
        s.pump(1.2)  # boot: capability + sessions load
        s.snap("01-sessions-panels")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\t", settle=0.3)  # Tab → context focus
        s.snap("03-context-focus")
        s.send("\x1b", settle=0.3)  # Esc → back to primary
        s.send("k")  # cursor back to sess-aaa (has events)
        s.send("\r", settle=0.1)  # Enter → session history panels
        s.pump(2.0)
        s.snap("04-events-panels")
        s.send("\t", settle=0.3)  # Tab → context focus (event card)
        s.snap("05-context-focus")
        s.send("\x1b", settle=0.3)  # unfocus → scroll the event list
        s.send(" ", settle=0.2)  # PageDown → row 10
        s.send("jj", settle=0.2)  # → row 12 (long-text event)
        s.snap("06-events-scrolled")
        s.send("\t", settle=0.3)  # Tab → context focus (overflowing card)
        s.send("j", settle=0.2)
        s.snap("07-context-scrolled")
        s.send("\x1b", settle=0.3)  # unfocus context
        s.send("\r", settle=0.3)  # Enter → expanded event detail
        s.snap("08-detail-expanded")
        s.send("\x1b", settle=0.3)  # Esc → back to sessions
        s.snap("09-back-to-sessions")
        # 's' search prompt: modal overlay over the sessions panels.
        s.send("s", settle=0.3)
        s.send("cache invalidation", settle=0.1)
        s.snap("10-search-overlay")
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("11-search-results")
        s.send("\x1b", settle=0.3)  # back to sessions
        # '?' help overlay.
        s.send("?")
        s.pump(0.3)
        s.snap("12-help-overlay")
        s.send("?", settle=0.2)  # '?' closes
        # Confirm-gated reindex: overlay → Esc cancel (no mutation).
        s.send("i", settle=0.4)
        s.snap("13-confirm-overlay")
        s.send("\x1b", settle=0.3)
        s.snap("14-after-cancel")
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the 92-col breakpoint the context
        # panel collapses to an on-demand sheet toggled by Tab.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(1.2)
        s.snap("01-narrow-primary-only")
        s.send("\t", settle=0.3)  # Tab → context sheet opens
        s.snap("02-narrow-sheet-open")
        s.send("j", settle=0.2)  # scroll inside the sheet
        s.snap("03-sheet-scrolled")
        s.send("\x1b", settle=0.3)  # Esc → close sheet
        s.snap("04-sheet-closed")
        s.set_size(COLS, ROWS)  # widen → docked context again
        s.pump(0.6)
        s.snap("05-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: click selects rows / focuses context,
        # wheel scrolls the focused panel.
        s = Session("mouse")
        s.pump(1.2)
        s.snap("01-before-click")
        # primary_inner ≈ x1..63, y2..27 at 100x30; click row index 1.
        s.mouse(0, 10, 3)
        s.snap("02-after-click-row2")
        # wheel down over primary → cursor nudge
        s.mouse(65, 10, 10)
        s.snap("03-after-wheel")
        # click inside the docked context panel (x≥65) → context focus
        s.mouse(0, 90, 5)
        s.snap("04-context-focused")
        # open the session history (sess-aaa has events), then
        # wheel-scroll the context card
        s.send("\x1b", settle=0.2)  # unfocus
        s.send("kkkk", settle=0.1)  # cursor back to sess-aaa
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.send(" ", settle=0.2)  # PageDown → row 10
        s.send("jj", settle=0.2)  # → row 12 (long-text event)
        s.mouse(0, 90, 5)  # focus context on the events card
        s.mouse(65, 90, 10)  # wheel down → context scroll
        s.snap("05-events-context-scrolled")
        s.send("\x1b", settle=0.2)  # unfocus context
        s.send("\x1b", settle=0.2)  # Events → Sessions
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
