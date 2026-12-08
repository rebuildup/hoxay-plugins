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
    session = os.environ.get("CONV_TUI_SESSION")
    if session:
        # Named-session pin: the resolved session socket must equal
        # HERDR_SOCKET_PATH or target resolution fails closed.
        env["HERDR_SESSION"] = session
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
        # tui-visual-v1: session console with header buttons, selected
        # summary row; history/search render as chromeless canvases,
        # detail as a chromeless canvas, and prompt/confirm/help as
        # shared-chrome dialogs.
        s = Session("main")
        s.pump(1.5)  # boot: capability + sessions load
        s.snap("01-console")
        s.send("j")
        s.pump(0.3)
        s.snap("02-selection-moved")
        s.send("k")  # back to claude:retry-test (has events)
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("03-events-canvas")
        s.send(" ", settle=0.2)  # PageDown → scroll event rows
        s.send("jj", settle=0.2)
        s.snap("04-history-scrolled")
        s.send("\r", settle=0.3)  # Enter → expanded event detail
        s.snap("05-detail-canvas")
        s.send("\x1b", settle=0.3)  # detail → console (v1 step-back)
        s.snap("06-back-to-console")
        # 's' search prompt modal.
        s.send("s", settle=0.3)
        s.send("cache", settle=0.1)
        s.snap("07-search-dialog")
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("08-search-canvas")
        s.send("\x1b", settle=0.3)  # back to console
        # '?' help overlay.
        s.send("?")
        s.pump(0.3)
        s.snap("09-help-dialog")
        s.send("?", settle=0.2)  # '?' closes
        # Confirm-gated reindex: overlay → Esc cancel (no mutation).
        s.send("i", settle=0.4)
        s.snap("10-confirm-dialog")
        s.send("\x1b", settle=0.3)
        s.snap("11-after-cancel")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8: the console degrades across the contract
        # width matrix (40/60/80/120) — header buttons drop
        # right-to-left, rows clip, dialogs clamp to the body.
        s = Session("narrow", cols=120, rows=30)
        s.pump(1.5)
        s.snap("01-w120")
        s.set_size(80, 26)
        s.pump(0.6)
        s.snap("02-w80")
        s.set_size(60, 22)
        s.pump(0.6)
        s.snap("03-w60")
        s.send("\r", settle=0.5)  # events canvas
        s.pump(2.0)
        s.snap("04-w60-events")
        s.send("\x1b", settle=0.3)
        s.set_size(40, 18)
        s.pump(0.6)
        s.snap("05-w40")
        s.send("?", settle=0.4)  # help dialog clamps at 40 cols
        s.pump(0.4)
        s.snap("06-w40-help")
        s.send("?", settle=0.3)
        s.set_size(120, 30)  # widen → full console again
        s.pump(0.8)
        s.snap("07-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5 + tui-visual-v1: click selects rows /
        # activates buttons, wheel scrolls the canvas or nudges the
        # selection, dialog rows/buttons are clickable. Clicks are
        # text-driven — the layout carries no fixed offsets.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Click a session row (devin:impl-tui label).
        pos = s.find_text("devin:impl-tui")
        assert pos, "devin:impl-tui row missing"
        s.mouse(0, pos[0] + 8, pos[1] + 1, settle=0.4)
        s.pump(0.3)
        s.snap("02-after-row-click")
        s.mouse(65, 10, 12)  # wheel down → cursor nudge
        s.pump(0.3)
        s.snap("03-after-wheel")
        # Click the search header button → prompt dialog.
        s.click_text(" search ", row=0, settle=0.5)
        s.snap("04-search-prompt")
        s.send("\x1b", settle=0.2)
        # Open claude:retry-test history via keyboard, then click an event row.
        s.send("kkkk", settle=0.1)  # cursor back to claude:retry-test
        s.send("\r", settle=0.1)
        s.pump(2.0)
        s.snap("05-events-canvas")
        pos = s.find_text_last("[user_message]")
        assert pos, "event row missing"
        s.mouse(0, pos[0] + 10, pos[1] + 1, settle=0.4)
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
