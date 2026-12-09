#!/usr/bin/env python3
"""PTY driver for the rebuildup.machines native TUI (tui-visual-v1 evidence).

Spawns `plugins/machines/bin/machines tui main` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by MACHINES_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones). MACHINES_TUI_HERDR points HERDR_BIN_PATH at the herdr stub that
serves the fixture machine inventory and refuses remote calls — probe
keys/chips are never exercised (they would attempt real SSH).

Usage:
  MACHINES_TUI_SOCKET=/path/to/herdr.sock \
  MACHINES_TUI_STATE=/path/to/state-dir \
  MACHINES_TUI_HERDR=spikes/machines-tui/herdr \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/machines-tui/drive.py [scenario]

Requires pyte (`python3 -m venv /tmp/pyte-venv && /tmp/pyte-venv/bin/pip
install pyte`).
"""
import fcntl
import json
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
EV = os.path.join(HERE, "..", "..", "docs", "verification", "machines-tui")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("MACHINES_TUI_SOCKET")
    if not socket_path:
        sys.exit("MACHINES_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    session = os.environ.get("MACHINES_TUI_SESSION")
    if session:
        # Named-session pin: the resolved session socket must equal
        # HERDR_SOCKET_PATH or target resolution fails closed.
        env["HERDR_SESSION"] = session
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
        self.frames = {}
        self.typefile = open(os.path.join(EV, f"{self.name}.typescript"), "wb")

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

    def find_text(self, needle, row=None):
        """(x, y) of the first cell whose row text contains `needle`.
        `row` restricts the search to one screen row."""
        rows = [row] if row is not None else range(self.screen.lines)
        for y in rows:
            text = "".join(
                self.screen.buffer[y][x].data or " " for x in range(self.screen.columns)
            )
            idx = text.find(needle)
            if idx >= 0:
                return idx, y
        return None

    def find_text_last(self, needle):
        """(x, y) of the LAST row containing `needle` (bottom-up)."""
        for y in range(self.screen.lines - 1, -1, -1):
            pos = self.find_text(needle, row=y)
            if pos:
                return pos
        return None

    def click_text(self, needle, row=None, settle=0.3):
        """Left-click the center of the first `needle` occurrence."""
        pos = self.find_text(needle, row)
        if pos is None:
            raise RuntimeError(f"click_text: {needle!r} not found")
        x, y = pos
        # SGR mouse coords are 1-based; pyte buffer cells are 0-based.
        self.mouse(0, x + max(1, len(needle) // 2) + 1, y + 1, settle=settle)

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
        self.frames[label] = len(self.raw)
        with open(os.path.join(EV, f"{self.name}.frames.json"), "w") as f:
            json.dump(self.frames, f, indent=1)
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
        rc = self.proc.returncode
        print(f"exit status: {rc}")
        if rc != 0:
            raise RuntimeError(f"{self.name}: unexpected exit status {rc}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # tui-visual-v1 §5: console (header `button()` chips, muted
        # summary row, themed machine rows, hint footer) + chromeless
        # scroll canvases for detail / capability / help. Probe keys
        # and chips are NOT exercised — they would attempt real SSH.
        s = Session("main")
        s.pump(2.0)  # boot: herdr machine list load via stub
        s.snap("01_console")
        s.send("j")
        s.snap("02_selected")
        # '/' list filter: draft, apply, then clear.
        s.send("/", settle=0.2)
        s.send("bravo", settle=0.2)
        s.snap("03_filter_draft")
        s.send("\r", settle=0.3)
        s.snap("04_filtered")
        s.send("/", settle=0.2)
        for _ in range(5):
            s.send("\x7f", settle=0.05)
        s.send("\r", settle=0.3)
        s.snap("05_filter_cleared")
        # Enter → detail canvas (cursor is on Alpha — the filter
        # round-trip resets it to the first row). Content fits at
        # 30 rows, so scroll keys are honest no-ops here; real
        # scrolling is exercised in the narrow scenario.
        s.send("\r", settle=0.5)
        s.pump(0.5)
        s.snap("06_detail")
        s.send("j", settle=0.2)
        s.snap("07_detail_tail")
        s.send("\x1b", settle=0.3)  # back to console
        # 'i' → capability info canvas.
        s.send("i", settle=0.5)
        s.snap("08_capability")
        s.send("\x1b", settle=0.3)
        # '?' → help canvas.
        s.send("?", settle=0.4)
        s.snap("09_help")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8: header chips degrade by width tier
        # (right-to-left drop, refresh last); rows ellipsize; the
        # console stays fully keyboard-navigable at every width.
        s = Session("narrow", cols=120, rows=24)
        s.pump(2.0)
        s.snap("01_w120")
        for w in (80, 60, 40):
            s.set_size(w, 18)
            s.pump(0.6)
            s.snap(f"02-w{w}")
        # Keyboard navigation still works at the narrowest width.
        s.send("j", settle=0.2)
        s.snap("03_w40_selected")
        s.send("\r", settle=0.5)
        s.pump(0.5)
        s.snap("04_w40_detail")
        # Short viewport: the detail canvas must actually scroll.
        s.set_size(100, 12)
        s.pump(0.5)
        s.snap("05_detail_short")
        for _ in range(3):
            s.send("j", settle=0.1)
        s.snap("06_detail_scrolled")
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)
        s.pump(0.6)
        s.snap("07_wide_again")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v1 §5: chip clicks open canvases, row clicks move
        # the cursor, wheel nudges the console selection or scrolls a
        # pushed view. Probe chips are never clicked.
        s = Session("mouse")
        s.pump(2.0)
        s.snap("01_before_click")
        # ' info ' chip (header row) → capability canvas.
        s.click_text(" info ", row=0)
        s.pump(0.5)
        s.snap("02_chip_info")
        s.send("\x1b", settle=0.3)
        # Row click selects the machine (does not open detail).
        s.click_text("Bravo")
        s.snap("03_row_click_selected")
        # Enter opens the detail canvas; shrink the viewport so the
        # wheel has real scroll travel, then scroll down/up.
        s.send("\r", settle=0.5)
        s.pump(0.5)
        s.set_size(100, 10)
        s.pump(0.5)
        s.snap("04_detail")
        s.mouse(65, 40, 5)
        s.snap("05_detail_scrolled")
        s.mouse(64, 40, 5)
        s.snap("06_detail_scrolled_up")
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)
        s.pump(0.5)
        # Wheel over the console list nudges the selection.
        s.mouse(65, 20, 12)
        s.snap("07_wheel_nudge")
        # ' refresh ' chip → honest list reload via the stub.
        s.click_text(" refresh ", row=0)
        s.pump(1.0)
        s.snap("08_after_refresh")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
