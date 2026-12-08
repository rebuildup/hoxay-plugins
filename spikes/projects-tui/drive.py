#!/usr/bin/env python3
"""PTY driver for the rebuildup.projects panel-centric TUI (Issue #398 evidence).

Spawns `projects tui main` under a real PTY against a scratch registry
(HERDR_PLUGIN_STATE_DIR/HERDR_PLUGIN_CONFIG_DIR pointed at throwaway
dirs), sends keystrokes, and snapshots the screen via pyte at each
step. Produces evidence/*.txt screen snapshots plus a raw ANSI
typescript per scenario.

No herdr socket is required: `list`/`show`/`settings get`/`scripts
list` are file-backed reads; `capability` fails closed so mutations
stay gated (the prompt overlay still opens — submit is never tested).

Usage:
  /tmp/pyte-venv/bin/python spikes/projects-tui/drive.py [scenario]

  PROJECTS_TUI_BIN overrides the binary (default: a locally built
target/release/projects).
  PROJECTS_TUI_STATE / PROJECTS_TUI_CONFIG override the scratch dirs
  (defaults: /tmp/projects-tui-state, /tmp/projects-tui-config).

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
REPO_ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
BIN = os.environ.get(
    "PROJECTS_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "projects")
)
STATE = os.environ.get("PROJECTS_TUI_STATE", "/tmp/projects-tui-state")
CONFIG = os.environ.get("PROJECTS_TUI_CONFIG", "/tmp/projects-tui-config")
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 120, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    env["HERDR_PLUGIN_STATE_DIR"] = STATE
    env["HERDR_PLUGIN_CONFIG_DIR"] = CONFIG
    # Pin the socket to the isolated tui542 session so `discover`
    # reads honest isolated workspaces, never the live session.
    # PROJECTS_TUI_HERDR_SOCKET overrides (e.g. a missing path to
    # exercise the disconnected path).
    env["HERDR_SOCKET_PATH"] = os.environ.get(
        "PROJECTS_TUI_HERDR_SOCKET",
        "/tmp/herdr-iso-tui542/xdg-config/herdr/sessions/tui542/herdr.sock",
    )
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui", "main"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=child_env(),
            close_fds=True,
        )
        os.close(slave)
        self.screen = pyte.Screen(COLS, ROWS)
        self.stream = pyte.Stream(self.screen)
        self.raw = bytearray()
        self.frames = {}
        self.typefile = open(os.path.join(EV, f"{name}.typescript"), "wb")

    def set_size(self, cols, rows):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        # Recreate the pyte screen/stream so snapshots match the new
        # geometry (raw typescript keeps accumulating).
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
        # `q` steps back (sheet → unfocus → pop) before quitting, so
        # send it a few times until the process exits.
        for _ in range(5):
            if self.proc.poll() is not None:
                break
            try:
                self.send("q", settle)
            except OSError:
                break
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
        # v2 console: title + chips + summary + item rows.
        s = Session("main")
        s.pump(1.2)  # registry list loads on a worker thread
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("/")
        s.send("hox", settle=0.3)
        s.snap("03-filtered")
        s.send("\r", settle=0.3)  # Enter commits filter
        s.snap("04-filtered-committed")
        # Enter on the filtered project → expanded detail overlay.
        s.send("\r", settle=1.0)
        s.snap("05-expanded-detail")
        s.send("\x1b", settle=0.4)  # Esc → back to console
        s.snap("06-back-to-console")
        s.quit()

    elif sc == "subviews":
        # Detail overlay → settings console → scripts console → back.
        s = Session("subviews")
        s.pump(1.2)
        s.send("\r", settle=1.0)  # open first project detail
        s.snap("01-expanded-detail")
        s.send("s", settle=1.0)  # push settings surface
        s.snap("02-settings-console")
        s.send("j", settle=0.3)
        s.snap("03-settings-selection")
        s.send("\x1b", settle=0.6)  # back to detail
        s.send("j", settle=1.0)  # 'j' on detail → push scripts
        s.snap("04-scripts-console")
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.quit()

    elif sc == "overlay":
        # Prompt overlay: 'n' register → repo path prompt; Esc cancels.
        # Then 'd' discover → select modal (bordered, clickable rows).
        s = Session("overlay")
        s.pump(1.2)
        s.send("n", settle=0.4)
        s.snap("01-register-prompt")
        s.send("/tmp/repos/typed", settle=0.2)
        s.snap("02-prompt-draft")
        s.send("\x1b", settle=0.3)  # cancel — nothing submitted
        s.snap("03-after-cancel")
        s.send("d", settle=9.0)  # discover → select modal if repos found
        s.snap("04-discover-modal")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8 width matrix: 120/80/60/40 — the console
        # stays a single column; chips degrade by clipping.
        s = Session("narrow")
        s.pump(1.2)
        s.snap("01-wide-console")
        s.set_size(80, 32)
        s.pump(0.4)
        s.snap("02-w80-console")
        s.set_size(60, 32)
        s.pump(0.4)
        s.snap("03-w60-console")
        s.set_size(40, 32)
        s.pump(0.4)
        s.snap("04-w40-console")
        s.send("\r", settle=1.0)
        # Wrapped detail exceeds the short viewport — scroll honestly.
        s.send("\x1b[6~", settle=0.3)
        s.send("\x1b[6~", settle=0.3)
        s.snap("05-w40-detail")
        s.send("\x1b", settle=0.4)
        s.set_size(120, 32)
        s.pump(0.4)
        s.snap("06-wide-console")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v1 §5 + tui-surfaces/v2 §5: SGR mouse — clicks hit
        # rows/chips by text, wheel scrolls the expanded canvas.
        s = Session("mouse")
        s.pump(1.2)
        s.snap("01-console")
        # Click the "Marketing site refresh" item row.
        s.click_text("Marketing site refresh", settle=0.4)
        s.snap("02-after-row-click")
        # Wheel down on the console moves the list cursor.
        pos = s.find_text("hoxay-plugins")
        assert pos, "hoxay row not found"
        s.mouse(65, pos[0] + 2, pos[1] + 1, settle=0.2)
        s.mouse(65, pos[0] + 2, pos[1] + 1, settle=0.2)
        s.snap("03-after-wheel")
        # Enter → expanded detail canvas; shrink the viewport so the
        # wrapped body actually scrolls, then wheel it.
        s.send("\r", settle=1.0)
        s.set_size(100, 14)
        s.pump(0.4)
        s.snap("04-detail")
        pos = s.find_text("repos")
        s.mouse(65, (pos[0] if pos else 10) + 2, 10, settle=0.2)
        s.mouse(65, (pos[0] if pos else 10) + 2, 10, settle=0.2)
        s.snap("05-detail-scrolled")
        s.set_size(120, 32)
        s.pump(0.4)
        # Click the settings chip (button affordance ` settings `).
        s.click_text(" settings ", settle=1.0)
        s.snap("06-settings-via-chip")
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
