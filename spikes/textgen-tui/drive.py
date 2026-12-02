#!/usr/bin/env python3
"""PTY driver for the rebuildup.textgen native TUI (Issue #404 panel evidence).

Spawns `plugins/textgen/bin/textgen tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by TEXTGEN_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones).

Usage:
  TEXTGEN_TUI_SOCKET=/path/to/herdr.sock \
  TEXTGEN_TUI_STATE=/path/to/state-dir \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/textgen-tui/drive.py [scenario]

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
    "TEXTGEN_TUI_BIN",
    os.path.join(REPO, "plugins", "textgen", "bin", "textgen"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("TEXTGEN_TUI_SOCKET")
    if not socket_path:
        sys.exit("TEXTGEN_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    state_dir = os.environ.get("TEXTGEN_TUI_STATE")
    if state_dir:
        env["HERDR_PLUGIN_STATE_DIR"] = state_dir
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
        # tui-surfaces/v2: console with header chips, selected-task
        # summary row, /-filterable task rows; Result is an expanded
        # overlay; Prompt/Select/Confirm are modal overlays.
        s = Session("main")
        s.pump(2.0)  # boot: capability fetch + task list load
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        # '/' list filter: committed draft row above the list.
        s.send("/", settle=0.2)
        s.send("guide", settle=0.2)
        s.snap("03-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("04-filtered")
        s.send("/", settle=0.2)
        s.send("\x1b", settle=0.2)  # Esc → clear filter
        # Enter on a task → generate flow: first modal over console.
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-flow-modal")
        s.send("\x1b", settle=0.3)  # Esc → cancel flow
        s.snap("06-flow-cancelled")
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 §4: at 70 cols chips drop by priority, rows
        # clip honestly, overlays go full-width.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(2.0)
        s.snap("01-narrow-console")
        s.send("j", settle=0.2)
        s.send("\r", settle=0.5)  # generate flow modal at narrow width
        s.pump(0.8)
        s.snap("02-narrow-modal")
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)  # widen → full console again
        s.pump(0.8)
        s.snap("03-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click selects task rows / activates
        # chips, wheel nudges the selection.
        s = Session("mouse")
        s.pump(2.0)
        s.snap("01-before-click")
        # Task rows start at buffer row 3 (summary row at 2, SGR 3+).
        s.mouse(0, 10, 5)
        s.snap("02-after-click-row")
        # wheel down over the list → cursor nudge
        s.mouse(65, 10, 10)
        s.snap("03-after-wheel")
        # click the generate chip (centered ~col 82) → generate-flow modal
        s.mouse(0, 82, 1)
        s.pump(0.8)
        s.snap("04-after-generate-click")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
