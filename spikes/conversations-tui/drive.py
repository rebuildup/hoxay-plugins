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
        # tui-surfaces/v2: session console with header chips, selected
        # summary row, history/search as `expanded` overlays, detail
        # overlay, and modal overlays (search prompt / reindex confirm /
        # help).
        s = Session("main")
        s.pump(1.5)  # boot: capability + sessions load
        s.snap("01-console")
        s.send("j")
        s.pump(0.3)
        s.snap("02-selection-moved")
        s.send("k")  # back to sess-aaa (has events)
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("03-history-overlay")
        s.send(" ", settle=0.2)  # PageDown → scroll event rows
        s.send("jj", settle=0.2)
        s.snap("04-history-scrolled")
        s.send("\r", settle=0.3)  # Enter → expanded event detail
        s.snap("05-detail-overlay")
        s.send("\x1b", settle=0.3)  # detail → console (v1 step-back)
        s.snap("06-back-to-console")
        # 's' search prompt modal.
        s.send("s", settle=0.3)
        s.send("cache", settle=0.1)
        s.snap("07-search-prompt")
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("08-search-results")
        s.send("\x1b", settle=0.3)  # back to console
        # '?' help overlay.
        s.send("?")
        s.pump(0.3)
        s.snap("09-help-overlay")
        s.send("?", settle=0.2)  # '?' closes
        # Confirm-gated reindex: overlay → Esc cancel (no mutation).
        s.send("i", settle=0.4)
        s.snap("10-confirm-overlay")
        s.send("\x1b", settle=0.3)
        s.snap("11-after-cancel")
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 narrow honesty: chips degrade by width,
        # title ellipsizes before the chip zone; overlays still float.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(1.5)
        s.snap("01-w70-console")
        s.set_size(48, ROWS)
        s.pump(0.6)
        s.snap("02-w48-console")
        s.set_size(40, ROWS)
        s.pump(0.6)
        s.snap("03-w40-console")
        s.set_size(COLS, ROWS)
        s.pump(0.6)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click selects console rows / hits chips,
        # wheel scrolls the top overlay or nudges the console cursor.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Session rows start at SGR row 4 (title=1, summary=2, row1=3? —
        # verify against snap: rows begin on the line after summary).
        s.mouse(0, 10, 5)  # click second session row (sess-bbb)
        s.pump(0.3)
        s.snap("02-after-row-click")
        s.mouse(65, 10, 12)  # wheel down → cursor nudge
        s.pump(0.3)
        s.snap("03-after-wheel")
        # Click the [ search ] chip (right-aligned header; spans ~68-77).
        s.mouse(0, 70, 1)
        s.pump(0.3)
        s.snap("04-search-prompt")
        s.send("\x1b", settle=0.2)
        # Open sess-aaa history via keyboard, then click an event row.
        s.send("kkkk", settle=0.1)  # cursor back to sess-aaa
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("05-history-overlay")
        s.mouse(0, 10, 4)  # click first event row → scroll/selection
        s.pump(0.3)
        s.snap("06-after-event-click")
        s.mouse(65, 10, 12)  # wheel down → event scroll
        s.pump(0.3)
        s.snap("07-after-event-wheel")
        s.send("\x1b", settle=0.2)
        s.send("\x1b", settle=0.2)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
