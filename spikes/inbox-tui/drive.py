#!/usr/bin/env python3
"""PTY driver for the rebuildup.inbox native TUI (Issue #291 visual evidence).

Spawns `plugins/inbox/bin/inbox tui` under a real PTY, sends keystrokes,
and snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by INBOX_TUI_SOCKET so
the TUI targets the isolated verification session (never the live one).
XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_DATA_HOME pass through unchanged so
the caller pins the isolated herdr/plugin dirs.

Usage:
  INBOX_TUI_SOCKET=/path/to/herdr.sock \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/inbox-tui/drive.py [scenario]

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
BIN = os.environ.get("INBOX_TUI_BIN", os.path.join(REPO, "plugins", "inbox", "bin", "inbox"))
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("INBOX_TUI_SOCKET")
    if not socket_path:
        sys.exit("INBOX_TUI_SOCKET is required (isolated herdr session socket)")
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
            self.proc.wait()
        self.typefile.close()
        print(f"exit status: {self.proc.poll()}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # tui-surfaces/v2 sectioned console: scope tabs, per-row action
        # chips, actions menu, snooze preset menu, clickable confirm.
        s = Session("main")
        s.pump(0.8)
        s.snap("01-console")
        s.send("j")
        s.snap("02-selected")
        s.send("\r")
        s.pump(0.3)
        s.snap("03-detail")
        s.send("\x1b", settle=0.2)
        # Sections: all / hidden / attention / back to inbox.
        s.send("2", settle=0.3)
        s.snap("04-section-all")
        s.send("3", settle=0.3)
        s.snap("05-section-hidden")
        s.send("4", settle=0.3)
        s.snap("06-section-attention")
        s.send("1", settle=0.3)
        # Actions menu (m) with disabled reasons.
        s.send("m", settle=0.3)
        s.snap("07-actions-menu")
        s.send("\x1b", settle=0.2)
        # Snooze preset menu (n).
        s.send("n", settle=0.3)
        s.snap("08-snooze-menu")
        s.send("\x1b", settle=0.2)
        # Filter field: '/' focuses, type, Enter commits live filter.
        s.send("/")
        s.send("p1", settle=0.2)
        s.snap("09-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("10-filtered")
        s.send("/\x7f\x7f\r", settle=0.3)  # clear filter
        s.snap("11-filter-cleared")
        # Confirm-gated mutation: settle cursor item.
        s.send("s", settle=0.5)
        s.snap("12-confirm-settle")
        s.send("y", settle=0.8)
        s.snap("13-after-settle")
        # Reconcile confirm.
        s.send("c", settle=0.4)
        s.snap("14-confirm-reconcile")
        s.send("y", settle=0.8)
        s.snap("15-after-reconcile")
        # Transition log section (5).
        s.send("5", settle=0.6)
        s.snap("16-log")
        s.send("j")
        s.pump(0.2)
        s.snap("17-log-scrolled")
        s.send("1", settle=0.3)
        # Help overlay.
        s.send("?", settle=0.3)
        s.snap("18-help")
        s.send("\x1b", settle=0.2)
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click section tab, item row, action chip,
        # menu row, confirm buttons; wheel scrolls the list.
        s = Session("mouse")
        s.pump(0.8)
        s.snap("01-console")
        # Click the "all" tab — tab strip is row 2 (0-based), tabs start
        # at x=1; "all" is the 2nd tab ≈ x=10 (1-based SGR col 10, row 3).
        s.send("\x1b[<0;10;3M\x1b[<0;10;3m", settle=0.4)
        s.snap("02-tab-all")
        s.send("1", settle=0.2)  # back to inbox section via key
        # Click the second item row: body starts at 0-based y=3, so the
        # second row is 0-based y=4 → SGR row 5.
        s.send("\x1b[<0;20;5M\x1b[<0;20;5m", settle=0.3)
        s.snap("03-row-click")
        # Click the [ actions ] chip on the first item row — verifies the
        # per-row chip hit geometry fixed in #436.
        for i, ln in enumerate(s.screen.display):
            j = ln.find("[ actions ]")
            if j >= 0:
                col = j + 3
                s.send(f"\x1b[<0;{col};{i+1}M\x1b[<0;{col};{i+1}m", settle=0.4)
                break
        s.snap("03b-chip-click")
        s.send("\x1b", settle=0.2)  # close the menu it opened
        # Wheel down once → cursor wraps/moves (2-item inbox list).
        s.send("\x1b[<65;20;6M", settle=0.2)
        s.snap("04-wheel")
        # Open actions menu via 'm', then click the "snooze" entry:
        # overlay inner.y=9, entries start inner.y+2 → snooze (idx 2)
        # sits at 0-based y=13 → SGR row 14.
        s.send("m", settle=0.3)
        s.snap("05-menu")
        s.send("\x1b[<0;30;14M\x1b[<0;30;14m", settle=0.4)
        s.snap("06-menu-click")
        s.send("\x1b", settle=0.2)  # leave whatever opened; back to list
        # Confirm overlay: 's' then click the [ yes ] chip. Confirm box
        # inner.y≈11, button row ≈0-based y=20 → SGR 21; yes chip at
        # inner.x+2 ≈ 0-based x=17 → SGR col 18.
        s.send("s", settle=0.5)
        s.snap("07-confirm")
        s.send("\x1b[<0;18;20M\x1b[<0;18;20m", settle=0.8)
        s.snap("08-after-confirm-click")
        s.quit()

    elif sc == "narrow":
        # v2 degrade: 70 cols — abbreviated tabs, chips reduce to the
        # actions menu, rows clip gracefully.
        s = Session("narrow")
        s.set_size(70, 30)
        s.pump(0.8)
        s.snap("01-narrow")
        s.send("j")
        s.send("m", settle=0.3)
        s.snap("02-narrow-menu")
        s.send("\x1b", settle=0.2)
        s.send("2", settle=0.3)
        s.snap("03-narrow-all")
        s.set_size(48, 24)
        s.pump(0.5)
        s.snap("04-narrow-48")
        s.set_size(36, 20)
        s.pump(0.5)
        s.snap("05-narrow-36")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
