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
        self.frames = {}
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
        """Left-click the center of the first `needle` occurrence.
        SGR mouse coords are 1-based; pyte buffer cells are 0-based."""
        pos = self.find_text(needle, row)
        if pos is None:
            raise RuntimeError(f"click_text: {needle!r} not found")
        x, y = pos
        self.mouse(0, x + max(1, len(needle) // 2) + 1, y + 1, settle=settle)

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
        # tui-visual-v1 §5.8: the console degrades across the contract
        # width matrix (40/60/80/120); header buttons drop
        # right-to-left, detail action buttons need >=72 cols.
        s = Session("narrow", cols=120, rows=30)
        s.pump(1.5)
        s.snap("01-w120")
        s.set_size(80, 26)
        s.pump(0.6)
        s.snap("02-w80")
        s.set_size(60, 22)
        s.pump(0.6)
        s.snap("03-w60")
        s.send("\r", settle=0.5)  # detail canvas; action buttons hidden <72
        s.pump(1.0)
        s.snap("04-w60-detail")
        s.send("v", settle=0.5)  # scrollback canvas
        s.pump(0.8)
        s.snap("05-w60-scrollback")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.set_size(40, 18)
        s.pump(0.6)
        s.snap("06-w40")
        s.send("\r", settle=0.5)  # detail canvas clamped at 40 cols
        s.pump(0.8)
        s.snap("07-w40-detail")
        s.send("\x1b", settle=0.3)
        s.set_size(120, 30)  # widen → full console again
        s.pump(0.8)
        s.snap("08-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5 + tui-visual-v1: click selects rows /
        # activates buttons, wheel scrolls the canvas or nudges the
        # selection, modal rows/buttons are clickable. Clicks are
        # text-driven — the layout carries no fixed offsets.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-before-click")
        # Click an agent row (the "codex" agent label row).
        pos = s.find_text_last("codex")
        assert pos, "codex agent row missing"
        s.mouse(0, pos[0] + 5, pos[1] + 1, settle=0.4)
        s.snap("02-after-click-row")
        # wheel down over the list → cursor nudge
        s.mouse(65, 10, 10)
        s.snap("03-after-wheel")
        # click the refresh header button → reload
        s.click_text(" refresh ", row=0, settle=1.0)
        s.snap("04-after-refresh-click")
        # click the start header button → start-flow select dialog
        s.click_text(" start ", row=0, settle=0.6)
        s.snap("05-start-select")
        s.send("\x1b", settle=0.3)
        # open detail, click the wait action button → status select
        pos = s.find_text_last("codex")
        s.mouse(0, pos[0] + 5, pos[1] + 1, settle=0.3)
        s.send("\r", settle=0.5)
        s.pump(1.0)
        s.snap("06-detail-canvas")
        s.click_text(" wait ", row=1, settle=0.6)
        s.snap("07-wait-select")
        s.send("\x1b", settle=0.3)  # select cancel → main console
        # 'f' focus → confirm dialog; click the confirm button
        s.send("\r", settle=0.5)    # reopen detail (cursor kept)
        s.pump(0.8)
        s.send("f", settle=0.4)
        s.pump(0.5)
        s.snap("08-confirm-dialog")
        pos = s.find_text_last("Focus")
        assert pos, "confirm button missing"
        s.mouse(0, pos[0] + 3, pos[1] + 1, settle=1.0)
        s.snap("09-after-confirm-click")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
