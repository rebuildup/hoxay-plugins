#!/usr/bin/env python3
"""PTY driver for the rebuildup.machines native TUI (Issue #408 panel evidence).

Spawns `plugins/artifacts/bin/artifacts tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by MACHINES_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones).

Usage:
  MACHINES_TUI_SOCKET=/path/to/herdr.sock \
  MACHINES_TUI_STATE=/path/to/state-dir \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/artifacts-tui/drive.py [scenario]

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
    "MACHINES_TUI_BIN",
    os.path.join(REPO, "plugins", "machines", "bin", "machines"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("MACHINES_TUI_SOCKET")
    if not socket_path:
        sys.exit("MACHINES_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    state_dir = os.environ.get("MACHINES_TUI_STATE")
    if state_dir:
        env["HERDR_PLUGIN_STATE_DIR"] = state_dir
    config_dir = os.environ.get("MACHINES_TUI_CONFIG")
    if config_dir:
        env["HERDR_PLUGIN_CONFIG_DIR"] = config_dir
    herdr_bin = os.environ.get("MACHINES_TUI_HERDR")
    if herdr_bin:
        env["HERDR_BIN_PATH"] = herdr_bin
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name, cols=COLS, rows=ROWS):
        self.name = name
        self.cols, self.rows = cols, rows
        self.master, slave = pty.openpty()
        self.set_size(cols, rows)
        self.proc = subprocess.Popen(
            [BIN, "tui", "main"], stdin=slave, stdout=slave, stderr=slave,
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
        # expanded detail/info/help views. Probe keys (p/a) are NOT
        # exercised — they would attempt real SSH to fixture hosts.
        s = Session("main")
        s.pump(2.0)  # boot: herdr machine list load
        s.snap("01-machines-panels")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\t", settle=0.3)  # Tab → context focus
        s.snap("03-context-focus")
        s.send("\x1b", settle=0.3)  # Esc → back to primary
        # '/' list filter inside the primary panel.
        s.send("/", settle=0.2)
        s.send("bravo", settle=0.2)
        s.snap("04-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("05-filtered")
        # Enter → expanded machine detail view.
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("06-detail-expanded")
        s.send("\x1b", settle=0.3)  # back to list
        # 'i' → capability info expanded view.
        s.send("i", settle=0.5)
        s.pump(0.5)
        s.snap("07-info-expanded")
        s.send("\x1b", settle=0.3)
        # '?' → help expanded view.
        s.send("?", settle=0.4)
        s.snap("08-help-expanded")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the 92-col breakpoint the context
        # panel collapses to an on-demand sheet toggled by Tab.
        s = Session("narrow", cols=70, rows=16)
        s.pump(2.0)
        s.snap("01-narrow-primary-only")
        s.send("\t", settle=0.3)  # Tab → context sheet opens
        s.snap("02-narrow-sheet-open")
        s.send("j", settle=0.2)  # scroll inside the sheet
        s.send("j", settle=0.2)
        s.snap("03-sheet-scrolled")
        s.send("\x1b", settle=0.3)  # Esc → close sheet
        s.snap("04-sheet-closed")
        s.set_size(COLS, ROWS)  # widen → docked context again
        s.pump(0.8)
        s.snap("05-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: click selects rows / focuses context,
        # wheel scrolls the focused panel or expanded view.
        s = Session("mouse")
        s.pump(2.0)
        s.snap("01-before-click")
        # primary_inner ≈ x1..62, y1..28 at 100x30; click row index 1.
        s.mouse(0, 10, 6)
        s.snap("02-after-click-row2")
        # wheel down over primary → cursor nudge
        s.mouse(65, 10, 12)
        s.snap("03-after-wheel")
        # click inside the docked context panel (x>=64) → context focus
        s.mouse(0, 90, 8)
        s.snap("04-context-focused")
        s.send("\x1b", settle=0.2)  # unfocus
        # click a valid primary row then open its detail; wheel scrolls.
        s.mouse(0, 10, 2)
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-detail-expanded")
        s.mouse(65, 90, 12)  # wheel down → detail scroll
        s.snap("06-detail-scrolled")
        s.send("\x1b", settle=0.2)  # back to list
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
