#!/usr/bin/env python3
"""PTY driver for the rebuildup.controls native TUI (Issue #403 panel evidence).

Spawns `plugins/controls/bin/controls tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by CONTROLS_TUI_SOCKET so
the TUI targets the isolated verification session (never the live one).

Usage:
  CONTROLS_TUI_SOCKET=/path/to/herdr.sock \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/controls-tui/drive.py [scenario]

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
    "CONTROLS_TUI_BIN",
    os.path.join(REPO, "plugins", "controls", "bin", "controls"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("CONTROLS_TUI_SOCKET")
    if not socket_path:
        sys.exit("CONTROLS_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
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
        # tui-surfaces/v2: console with header chips, selected-agent
        # summary row, hit-region agent rows; Detail/Scrollback are
        # expanded overlays; Prompt/Select/Confirm/Help are modals.
        s = Session("main")
        s.pump(1.5)  # boot: capability + agent list load
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\r", settle=0.5)  # Enter → expanded agent detail + action chips
        s.pump(1.0)
        s.snap("03-detail-expanded")
        s.send("j", settle=0.2)  # scroll detail body
        s.snap("04-detail-scrolled")
        # 'n' rename → prompt overlay over the expanded detail.
        s.send("n", settle=0.4)
        s.snap("05-prompt-overlay")
        s.send("\x1b", settle=0.3)  # Esc → cancel → back to agent list
        s.snap("06-after-prompt-cancel")
        # Re-open detail, 'f' focus → confirm overlay with buttons.
        s.send("\r", settle=0.4)
        s.pump(1.0)
        s.send("f", settle=0.4)
        s.snap("07-confirm-overlay")
        s.send("\x1b", settle=0.3)  # Esc → cancel → back to agent list
        s.snap("08-back-to-agents")
        # '/' filter draft on the console list.
        s.send("/", settle=0.2)
        s.send("claude", settle=0.2)
        s.snap("09-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("10-filtered")
        s.send("/", settle=0.2)
        s.send("\x1b", settle=0.2)  # Esc → clear filter
        # 's' start flow → select overlay.
        s.send("s", settle=0.5)
        s.snap("11-select-overlay")
        s.send("\x1b", settle=0.3)
        # '?' help overlay.
        s.send("?", settle=0.3)
        s.snap("12-help-overlay")
        s.send("?", settle=0.2)  # '?' closes
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 §4: at 70 cols the console degrades honestly —
        # chips drop by priority, rows clip, no two-column context panel.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(1.5)
        s.snap("01-narrow-console")
        s.send("j", settle=0.2)
        s.send("\r", settle=0.5)  # detail expanded; chips need >=72 inner
        s.pump(1.0)
        s.snap("02-narrow-detail")
        s.send("v", settle=0.5)  # scrollback expanded overlay
        s.pump(0.8)
        s.snap("03-narrow-scrollback")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)  # widen → full console again
        s.pump(0.8)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click selects rows / activates chips,
        # wheel scrolls the expanded view or nudges the selection.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-before-click")
        # Agent rows start at buffer row 2 (SGR row 3); click row 2.
        s.mouse(0, 10, 4)
        s.snap("02-after-click-row")
        # wheel down over the list → cursor nudge
        s.mouse(65, 10, 10)
        s.snap("03-after-wheel")
        # click the refresh chip (right edge of header row, SGR row 1)
        s.mouse(0, 95, 1)
        s.pump(1.0)
        s.snap("04-after-refresh-click")
        # click the start chip → start-flow select overlay
        s.mouse(0, 83, 1)
        s.pump(0.6)
        s.snap("05-start-select")
        s.send("\x1b", settle=0.3)
        # open detail, click the [ wait ] action chip → status select
        s.mouse(0, 10, 4)
        s.send("\r", settle=0.5)
        s.pump(1.0)
        s.snap("06-detail-expanded")
        s.mouse(0, 50, 3)  # [ wait ] chip on the detail chips row
        s.pump(0.6)
        s.snap("07-wait-select")
        s.send("\x1b", settle=0.3)  # select cancel → Main
        s.send("\r", settle=0.5)    # reopen detail (cursor kept)
        s.pump(0.8)
        # 'f' focus → confirm overlay; click the [ Focus ] button
        s.send("f", settle=0.4)
        s.pump(0.5)
        s.snap("08-confirm-overlay")
        s.mouse(0, 18, 13)  # [ Focus ] button
        s.pump(1.0)
        s.snap("09-after-confirm-click")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
