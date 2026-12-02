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
        # tui-surfaces/v2: console with action chips + summary row +
        # hit-region rows; Detail/ScrollDetail are expanded overlays,
        # Prompt/Select/Confirm/Help are modal overlays.
        s = Session("main")
        s.pump(1.5)  # boot: capability + list load
        s.snap("01-console")
        s.send("j")
        s.snap("02-selected")
        # '/' list filter.
        s.send("/", settle=0.2)
        s.send("artifact-3", settle=0.2)
        s.snap("03-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("04-filtered")
        # Enter → expanded artifact detail overlay.
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-detail-overlay")
        # 'd' on detail → delete confirm modal overlay.
        s.send("d", settle=0.5)
        s.snap("06-delete-confirm")
        s.send("n", settle=0.3)  # cancel (n = cancel)
        s.send("\x1b", settle=0.3)  # back to console
        # 'v' → verify-all ScrollDetail expanded overlay.
        s.send("v", settle=0.6)
        s.pump(0.8)
        s.snap("07-verify-overlay")
        s.send("\x1b", settle=0.3)
        # '?' → help modal overlay.
        s.send("?", settle=0.4)
        s.snap("08-help-overlay")
        s.send("\x1b", settle=0.3)
        # 'n' register → first flow screen (prompt modal overlay).
        s.send("n", settle=0.5)
        s.snap("09-register-flow")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 §6: chips degrade by width tier; the console
        # stays fully keyboard-navigable at every width.
        s = Session("narrow", cols=70, rows=16)
        s.pump(1.5)
        s.snap("01-narrow-70")
        s.set_size(44, 18)
        s.pump(0.5)
        s.snap("02-narrow-44")
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("03-narrow-detail")
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)
        s.pump(0.6)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click selects rows, wheel nudges the
        # selection or scrolls an expanded view, chip clicks open the
        # matching flow.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-before-click")
        # Click the second item row (header y=1, meta/summary y=2-3,
        # rows start y=4 at 100x30 with no meta lines).
        s.mouse(0, 10, 5)
        s.snap("02-after-click-row2")
        # Wheel down over the list → cursor nudge.
        s.mouse(65, 10, 8)
        s.snap("03-after-wheel")
        # Click the [ search ] chip (cols ~79-88 on the header row)
        # → search prompt modal.
        s.mouse(0, 83, 1)
        s.pump(0.5)
        s.snap("04-chip-search")
        s.send("\x1b", settle=0.3)
        # Open detail via Enter; wheel scrolls the expanded overlay.
        s.mouse(0, 10, 4)
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-detail-overlay")
        s.mouse(65, 40, 12)
        s.snap("06-detail-scrolled")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
