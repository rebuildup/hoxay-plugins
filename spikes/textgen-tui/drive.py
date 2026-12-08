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
        """(x, y) of the LAST row containing `needle` (bottom-up) —
        used to hit dialog rows that overlap console rows."""
        for y in range(self.screen.lines - 1, -1, -1):
            pos = self.find_text(needle, row=y)
            if pos:
                return pos
        return None

    def click_text(self, needle, row=None, settle=0.3, last=False):
        """Left-click the center of the first `needle` occurrence
        (or the last row's occurrence with `last=True`)."""
        pos = self.find_text_last(needle) if last else self.find_text(needle, row)
        if pos is None:
            raise RuntimeError(f"click_text: {needle!r} not found")
        x, y = pos
        # SGR mouse coords are 1-based; pyte buffer cells are 0-based.
        self.mouse(0, x + max(1, len(needle) // 2) + 1, y + 1, settle=settle)

    def wheel(self, delta, settle=0.25):
        """Wheel event: positive delta scrolls down (button 65),
        negative up (button 64)."""
        for _ in range(abs(delta)):
            self.mouse(65 if delta > 0 else 64, 10, 10, settle=settle)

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
        # tui-visual-v1: themed console (title + button() chips),
        # muted summary row, themed SelectList rows; the generate
        # flow walks provider select → model/git-pane prompts →
        # read-only git-context preview → chromeless Result canvas;
        # opt-in tasks open a raised confirm dialog.
        s = Session("main")
        s.pump(2.0)  # boot: capability fetch + task list load
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        # commit_message is task index 2 → Enter starts the flow.
        s.send("j")
        s.send("\r", settle=0.5)
        s.pump(0.5)
        s.snap("03-provider-select")
        s.send("\r", settle=0.4)  # pick "(default provider resolution)"
        s.snap("04-model-prompt")
        s.send("\r", settle=0.4)  # skip model override
        s.snap("05-git-pane-prompt")
        s.send("w1:p2", settle=0.2)
        s.send("\r", settle=0.3)
        s.pump(2.0)  # read-only git-context preview task
        s.snap("06-result-under-prompt")
        s.send("\x1b", settle=0.4)  # Esc → cancel flow + field prompt
        s.snap("07-result-canvas")
        s.send("\x1b", settle=0.3)  # pop Result → console
        s.snap("08-console-again")
        # review_guide (index 4) opens the opt-in confirm dialog.
        s.send("jj")
        s.send("\r", settle=0.5)
        s.pump(0.5)
        s.snap("09-optin-confirm")
        s.send("\x1b", settle=0.3)
        # '/' list filter: committed draft row above the list.
        s.send("/", settle=0.2)
        s.send("guide", settle=0.2)
        s.snap("10-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("11-filtered")
        s.send("/", settle=0.2)
        s.send("\x1b", settle=0.2)  # Esc → clear filter
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8 width matrix: 120/80/60/40 — chips drop
        # by priority, rows clip honestly, dialogs stay centered.
        s = Session("narrow", cols=120, rows=ROWS)
        s.pump(2.0)
        s.snap("01-w120")
        for w, label in ((80, "02-w80"), (60, "03-w60"), (40, "04-w40")):
            s.set_size(w, ROWS)
            s.pump(0.8)
            s.snap(label)
        s.send("j", settle=0.2)
        s.send("\r", settle=0.5)  # provider select at 40 cols
        s.pump(0.6)
        s.snap("05-w40-select")
        s.send("\x1b", settle=0.3)
        s.set_size(COLS, ROWS)  # widen → full console again
        s.pump(0.8)
        s.snap("06-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v1 §5: text-driven clicks select task rows /
        # activate chips / pick dialog rows; the wheel nudges the
        # selection and scrolls the Result canvas.
        s = Session("mouse")
        s.pump(2.0)
        s.snap("01-before-click")
        s.click_text("commit_message")
        s.snap("02-after-click-row")
        s.wheel(1)  # wheel down → cursor nudges +3 (wrapping walk)
        s.snap("03-after-wheel")
        s.click_text("commit_message")  # back to the git task
        s.click_text("generate", row=0)  # header chip, top row
        s.pump(0.6)
        s.snap("04-provider-select")
        s.click_text("(default provider resolution)", last=True)
        s.pump(0.4)
        s.send("\r", settle=0.4)  # skip model override
        s.snap("05-git-pane-prompt")
        s.send("w1:p2", settle=0.2)
        s.send("\r", settle=0.3)
        s.pump(2.0)  # git-context preview → Result canvas + prompt
        s.send("\x1b", settle=0.4)  # cancel flow → clean canvas
        s.snap("06-result-canvas")
        s.send("\x1b", settle=0.3)  # pop Result → console
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
