#!/usr/bin/env python3
"""PTY driver for the rebuildup.mcp diagnostics TUI (v2 console, issue #446).

Spawns `plugins/mcp/bin/mcp tui` under a real PTY, sends keystrokes, and
snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The mcp diagnostics surface reads the plugin's own in-process
capability document — no herdr socket is required. The child env is
still scrubbed of every ambient HERDR_* variable for hygiene; if
MCP_TUI_SOCKET is set it is pinned as HERDR_SOCKET_PATH.

Usage:
  MCP_TUI_BIN=/path/to/mcp /tmp/pyte-venv/bin/python spikes/mcp-tui/drive.py [scenario]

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
BIN = os.environ.get("MCP_TUI_BIN", os.path.join(REPO, "plugins", "mcp", "bin", "mcp"))
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 110, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("MCP_TUI_SOCKET")
    if socket_path:
        env["HERDR_SOCKET_PATH"] = socket_path
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui"], stdin=slave, stdout=slave, stderr=slave,
            env=child_env(), close_fds=True,
        )
        os.close(slave)
        self.screen = pyte.Screen(COLS, ROWS)
        self.stream = pyte.Stream(self.screen)
        self.raw = bytearray()
        self.typefile = open(os.path.join(EV, f"{name}.typescript"), "wb")

    def set_size(self, cols, rows):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        # Recreate the pyte screen/stream so snapshots match the new
        # geometry (raw typescript keeps accumulating).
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
        s = Session("main")
        s.pump(1.0)
        s.snap("01-console")
        s.send("j")
        s.snap("02-selected")
        s.send("\r")
        s.pump(0.3)
        s.snap("03-expanded-detail")
        s.send("\x1b", settle=0.2)  # Esc: overlay back to console
        # '/' filter: narrow to tools only.
        s.send("/")
        s.send("herdr", settle=0.1)
        s.snap("04-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("05-filtered")
        s.send("/", settle=0.1)
        for _ in range(5):
            s.send("\x7f", settle=0.02)
        s.send("\r", settle=0.3)
        s.snap("06-filter-cleared")
        # Kind cycle: all → tools → plugins → all.
        s.send("f", settle=0.3)
        s.snap("06b-kind-tools")
        s.send("f", settle=0.3)
        s.snap("06c-kind-plugins")
        s.send("f", settle=0.3)  # plugins → all
        # Expanded document views.
        s.send("o", settle=0.3)
        s.snap("07-expanded-overview")
        s.send("\x1b", settle=0.2)
        s.send("i", settle=0.3)
        s.snap("08-expanded-reference")
        s.send("\x1b", settle=0.2)
        s.send("v", settle=0.3)
        s.snap("09-expanded-raw")
        s.send("\x1b", settle=0.2)
        # Help overlay.
        s.send("?", settle=0.3)
        s.snap("10-help-overlay")
        s.send("\x1b", settle=0.2)
        # Capability reload via key.
        s.send("r", settle=0.5)
        s.snap("11-reloaded")
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 §6: chips degrade by width tier; the console
        # stays fully keyboard-navigable at every width.
        s = Session("narrow")
        s.set_size(70, 32)
        s.pump(1.0)
        s.snap("01-narrow-70")
        s.set_size(44, 18)
        s.pump(0.5)
        s.snap("02-narrow-44")
        s.send("j", settle=0.2)
        s.send("\r", settle=0.3)
        s.snap("03-narrow-detail")
        s.send("\x1b", settle=0.2)
        s.set_size(110, 32)
        s.pump(0.4)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: SGR mouse — click selects a row, wheel
        # moves the selection, chip clicks open overlays.
        s = Session("mouse")
        s.pump(1.0)
        s.snap("01-before-click")
        # Click the third item row (header y=1, summary y=2, rows from y=3).
        s.send("\x1b[<0;10;5M\x1b[<0;10;5m", settle=0.3)
        s.snap("02-after-click-row3")
        # Wheel down twice → selection moves down.
        s.send("\x1b[<65;10;7M", settle=0.2)
        s.send("\x1b[<65;10;7M", settle=0.2)
        s.snap("03-after-wheel")
        # Click the [ overview ] chip on the header row (right-aligned
        # chip zone; overview sits left of reference/raw/refresh).
        s.send("\x1b[<0;68;1M\x1b[<0;68;1m", settle=0.3)
        s.snap("04-chip-overview")
        s.send("\x1b", settle=0.2)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
