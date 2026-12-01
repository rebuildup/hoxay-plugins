#!/usr/bin/env python3
"""PTY driver for the rebuildup.artifacts native TUI (Issue #404 panel evidence).

Spawns `plugins/artifacts/bin/artifacts tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by ARTIFACTS_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones).

Usage:
  ARTIFACTS_TUI_SOCKET=/path/to/herdr.sock \
  ARTIFACTS_TUI_STATE=/path/to/state-dir \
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
    "ARTIFACTS_TUI_BIN",
    os.path.join(REPO, "plugins", "artifacts", "bin", "artifacts"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("ARTIFACTS_TUI_SOCKET")
    if not socket_path:
        sys.exit("ARTIFACTS_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    state_dir = os.environ.get("ARTIFACTS_TUI_STATE")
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
        # tui-surfaces/v1: docked primary+context panels, Tab focus,
        # expanded detail, overlay screens (help/select/confirm/prompt).
        s = Session("main")
        s.pump(1.5)  # boot: capability + list load
        s.snap("01-artifacts-panels")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\t", settle=0.3)  # Tab → context focus
        s.snap("03-context-focus")
        s.send("\x1b", settle=0.3)  # Esc → back to primary
        # '/' list filter: draft row inside the primary panel.
        s.send("/", settle=0.2)
        s.send("artifact-3", settle=0.2)
        s.snap("04-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("05-filtered")
        # Enter → expanded detail view (filtered selection).
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("06-detail-expanded")
        # 'd' on detail → delete confirm overlay.
        s.send("d", settle=0.5)
        s.snap("07-delete-confirm")
        s.send("n", settle=0.3)  # cancel (n = cancel)
        s.send("\x1b", settle=0.3)  # back to list
        # '?' → help overlay over the panels.
        s.send("?", settle=0.4)
        s.snap("08-help-overlay")
        s.send("\x1b", settle=0.3)
        # 'n' register → first flow screen (select/prompt overlay).
        s.send("n", settle=0.5)
        s.snap("09-register-flow")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the 92-col breakpoint the context
        # panel collapses to an on-demand sheet toggled by Tab.
        s = Session("narrow", cols=70, rows=12)
        s.pump(1.5)
        s.snap("01-narrow-primary-only")
        s.send("\t", settle=0.3)  # Tab → context sheet opens
        s.snap("02-narrow-sheet-open")
        s.send("j", settle=0.2)  # scroll inside the sheet (clamped)
        s.snap("03-sheet-scrolled")
        s.send("\x1b", settle=0.3)  # Esc → close sheet
        s.snap("04-sheet-closed")
        s.set_size(COLS, ROWS)  # widen → docked context again
        s.pump(0.8)
        s.snap("05-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: click selects rows / focuses context,
        # wheel scrolls the focused panel.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-before-click")
        # primary_inner ≈ x1..62, y1..28 at 100x30; click row index 1.
        s.mouse(0, 10, 6)
        s.snap("02-after-click-row2")
        # wheel down over primary → cursor nudge
        s.mouse(65, 10, 12)
        s.snap("03-after-wheel")
        # click inside the docked context panel (x≥64) → context focus
        s.mouse(0, 90, 8)
        s.snap("04-context-focused")
        s.send("\x1b", settle=0.2)  # unfocus
        # click a primary row then open its detail; wheel scrolls it.
        s.mouse(0, 10, 6)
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
