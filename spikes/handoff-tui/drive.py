#!/usr/bin/env python3
"""PTY driver for the rebuildup.handoff native TUI (Issue #404 panel evidence).

Spawns `plugins/handoff/bin/handoff tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by HANDOFF_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones).

Usage:
  HANDOFF_TUI_SOCKET=/path/to/herdr.sock \
  HANDOFF_TUI_STATE=/path/to/state-dir \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/handoff-tui/drive.py [scenario]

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
    "HANDOFF_TUI_BIN",
    os.path.join(REPO, "plugins", "handoff", "bin", "handoff"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("HANDOFF_TUI_SOCKET")
    if not socket_path:
        sys.exit("HANDOFF_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    state_dir = os.environ.get("HANDOFF_TUI_STATE")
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
        # tui-visual-v2 §3.10.1: four-band console — context strip
        # actions, scope strip summary/`/` filter, ListRow records,
        # status-band hints. Detail and Scroll render as chromeless
        # canvases; Prompt/Select/Confirm are shared-chrome dialogs.
        # Clicks are text-driven.
        s = Session("main")
        s.pump(1.5)  # boot: capability + list load
        s.snap("01-console")
        s.send("j")
        s.pump(0.3)
        s.snap("02-selection-moved")
        s.send("jjjj", settle=0.2)  # last record: delivered, long status
        s.send("\r", settle=0.1)  # Enter → detail load task
        s.pump(1.5)
        s.snap("03-detail-canvas")
        s.send("j", settle=0.2)  # scroll key (content fits → clamped)
        s.snap("04-after-scroll-key")
        # 'i' resume-info → chromeless scroll canvas.
        s.send("i", settle=0.5)
        s.pump(1.5)
        s.snap("05-scroll-canvas")
        s.send("\x1b", settle=0.3)  # Esc → back to detail
        s.send("\x1b", settle=0.3)  # Esc → back to records
        s.snap("06-back-to-console")
        # 'f' status filter → select dialog over the console.
        s.send("f", settle=0.4)
        s.snap("07-filter-dialog")
        s.send("\x1b", settle=0.3)
        # 'c' create flow → source-pane picker dialog.
        s.send("c", settle=0.5)
        s.snap("08-create-dialog")
        s.send("\x1b", settle=0.3)
        # '/' list filter: draft row above the list.
        s.send("/", settle=0.2)
        s.send("pending", settle=0.2)
        s.snap("09-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("10-filtered")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v2 §5: the console degrades across the contract
        # width matrix (120/80/60/40) — context actions shed
        # right-to-left, rows clip honestly, dialogs clamp to the body.
        s = Session("narrow", cols=120, rows=30)
        s.pump(1.5)
        s.snap("01-w120")
        s.set_size(80, 26)
        s.pump(0.6)
        s.snap("02-w80")
        s.set_size(60, 22)
        s.pump(0.6)
        s.snap("03-w60")
        s.send("jjjjj", settle=0.15)  # delivered record: long status
        s.send("\r", settle=0.3)  # detail canvas at 60 cols
        s.pump(1.5)
        s.snap("04-w60-detail")
        s.send("\x1b", settle=0.3)
        s.set_size(40, 18)
        s.pump(0.6)
        s.snap("05-w40")
        s.send("k", settle=0.15)  # cursor pos5→4: failed record, long status
        s.send("\r", settle=0.3)  # detail canvas scrolls at 40x18
        s.pump(1.5)
        s.snap("06-w40-detail")
        s.send("j", settle=0.2)
        s.snap("07-w40-detail-scrolled")
        s.send("\x1b", settle=0.3)
        s.send("f", settle=0.4)  # filter dialog clamps at 40 cols
        s.pump(0.4)
        s.snap("08-w40-dialog")
        s.send("\x1b", settle=0.3)
        s.set_size(120, 30)  # widen → full console again
        s.pump(0.8)
        s.snap("09-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v2 §5: click selects rows / activates chips,
        # wheel scrolls the detail canvas or nudges the selection,
        # dialog rows/buttons are clickable. Clicks are text-driven —
        # the layout carries no fixed offsets.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Click a record row via its unique status badge (the
        # superseded record is the only one carrying that badge).
        s.click_text("superseded", settle=0.4)
        s.pump(0.3)
        s.snap("02-after-row-click")
        s.mouse(65, 10, 12)  # wheel down → cursor nudge
        s.pump(0.3)
        s.snap("03-after-wheel")
        # Open the detail canvas via Enter on the delivered record
        # (oldest row; cursor wraps back to it), then wheel-scroll.
        s.send("jjjjj", settle=0.15)
        s.send("\r", settle=0.1)
        s.pump(1.5)
        s.snap("04-detail-canvas")
        s.mouse(65, 10, 12)  # wheel down → detail scroll (clamped: fits)
        s.pump(0.3)
        s.snap("05-after-detail-wheel")
        # 'i' resume-info → scroll canvas, then wheel over it.
        s.send("i", settle=0.5)
        s.pump(1.5)
        s.snap("06-scroll-canvas")
        s.mouse(65, 10, 12)  # wheel → scroll (clamped: content fits)
        s.pump(0.3)
        s.snap("07-after-scroll-wheel")
        s.send("\x1b", settle=0.3)  # back to detail
        # Click the detail ` reload ` chip → detail_reload task.
        s.click_text(" reload ", row=0, settle=0.5)
        s.pump(1.2)
        s.snap("08-after-reload-click")
        s.send("\x1b", settle=0.3)  # back to console
        # Click the ` create ` header chip → source-pane picker dialog.
        s.click_text(" create ", row=0, settle=0.5)
        s.snap("09-create-dialog")
        # Click a pane row inside the dialog → activates the pick and
        # advances to the strategy picker. The pane title is unique to
        # the dialog (console rows also carry `src w1:pN` metadata).
        pos = s.find_text("Fix flaky retry test")
        assert pos, "pane row missing"
        s.mouse(0, pos[0] + 6, pos[1] + 1, settle=0.4)
        s.pump(0.4)
        s.snap("10-after-pane-click")
        s.send("\x1b", settle=0.3)  # dismiss strategy dialog
        # Click the ` refresh ` header chip → list reload.
        s.click_text(" refresh ", row=0, settle=0.5)
        s.pump(1.0)
        s.snap("11-after-refresh-click")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
