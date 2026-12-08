#!/usr/bin/env python3
"""PTY driver for the rebuildup.automations v2 console TUI (Issue #442 evidence).

Spawns `automations tui main` under a real PTY against a scratch state
dir (HERDR_PLUGIN_STATE_DIR/HERDR_PLUGIN_CONFIG_DIR pointed at
throwaway dirs pre-seeded via `automations create`/`fire`), sends
keystrokes, and snapshots the screen via pyte at each step. Produces
evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

No herdr socket is required for the read surfaces: `list`/`runs` are
state.json reads; `capability` fails closed so mutations stay gated
(prompts still open — submit is never tested).

Usage:
  /tmp/pyte-venv/bin/python spikes/automations-tui/drive.py [scenario]

  AUTO_TUI_BIN overrides the binary (default: a locally built
  target/release/automations).
  AUTO_TUI_STATE / AUTO_TUI_CONFIG override the scratch dirs
  (defaults: /tmp/auto-tui-state, /tmp/auto-tui-config).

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
    "AUTO_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "automations")
)
STATE = os.environ.get("AUTO_TUI_STATE", "/tmp/auto-tui-state")
CONFIG = os.environ.get("AUTO_TUI_CONFIG", "/tmp/auto-tui-config")
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 120, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    env["HERDR_PLUGIN_STATE_DIR"] = STATE
    env["HERDR_PLUGIN_CONFIG_DIR"] = CONFIG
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

    def mouse(self, button, col, row, settle=0.2):
        self.send(f"\x1b[<{button};{col};{row}M", settle)
        if button == 0:
            self.send(f"\x1b[<{button};{col};{row}m", settle)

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
        # `q` steps back (sheet → unfocus → pop → quit) before exiting,
        # so send it a few times until the process exits.
        for _ in range(6):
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
        # v2 console: header chips, selected-task summary, task rows;
        # detail/runs/drivers float as expanded overlays.
        s = Session("main")
        s.pump(1.5)  # task list loads on a worker thread
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\r", settle=1.2)  # Enter → task detail overlay
        s.snap("03-detail-overlay")
        s.send("\x1b", settle=0.5)  # Esc → back to console
        s.snap("04-back-to-console")
        s.send("a", settle=0.5)  # actions menu for selected task
        s.snap("05-actions-menu")
        s.send("\x1b", settle=0.4)  # Esc → close menu
        s.send("H", settle=1.2)  # all-runs overlay
        s.snap("06-runs-overlay")
        s.send("\x1b", settle=0.5)
        s.send("d", settle=1.5)  # drivers overlay
        s.snap("07-drivers-overlay")
        s.send("\x1b", settle=0.5)
        s.quit()

    elif sc == "menus":
        # v2 §3.1: action chips + select menus are clickable; wizard
        # prompts stay boxed overlays.
        s = Session("menus")
        s.pump(1.5)
        s.send("j")
        s.send("a", settle=0.5)
        s.snap("01-actions-menu")
        s.send("\x1b", settle=0.4)
        s.send("n", settle=0.5)  # create wizard → name prompt
        s.snap("02-name-prompt")
        s.send("scratch task", settle=0.2)
        s.snap("03-prompt-draft")
        s.send("\x1b", settle=0.3)  # cancel — nothing submitted
        s.snap("04-after-cancel")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8: the console degrades across the contract
        # width matrix (40/60/80/120); header buttons drop
        # right-to-left and rows clip honestly.
        s = Session("narrow")
        s.set_size(120, 32)
        s.pump(1.5)
        s.snap("01-w120")
        s.set_size(80, 26)
        s.pump(0.6)
        s.snap("02-w80")
        s.set_size(60, 22)
        s.pump(0.6)
        s.snap("03-w60")
        s.send("\r", settle=1.2)  # task detail canvas at 60 cols
        s.snap("04-w60-detail")
        s.send("\x1b", settle=0.5)
        s.set_size(40, 18)
        s.pump(0.6)
        s.snap("05-w40")
        s.send("a", settle=0.5)  # actions dialog clamped at 40 cols
        s.snap("06-w40-actions")
        s.send("\x1b", settle=0.4)
        s.set_size(120, 32)
        s.pump(0.6)
        s.snap("07-wide-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5 + tui-visual-v1: click selects rows, wheel
        # nudges the selection, header buttons and dialog rows are
        # clickable. Clicks are text-driven — the layout carries no
        # fixed row offsets.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Click the "standup digest" task row → selects it. The name
        # also appears in the summary row above, so take the LAST
        # occurrence (the list row).
        pos = s.find_text_last("standup digest")
        assert pos, "standup digest row missing"
        s.mouse(0, pos[0] + 5, pos[1] + 1, settle=0.4)
        s.snap("02-after-row-click")
        # Wheel down over the list → cursor nudge.
        s.mouse(65, 10, 8)
        s.mouse(65, 10, 8)
        s.snap("03-after-wheel")
        # Click the actions header button → actions dialog.
        s.click_text(" actions ", row=0, settle=0.5)
        s.snap("04-actions-menu")
        # Click the "run now" row directly → confirm dialog.
        s.click_text("run now", settle=0.5)
        s.snap("05-run-now-confirm")
        s.send("\x1b", settle=0.4)  # cancel — nothing submitted
        # (cancelling the confirm drops the whole modal stack — the
        # actions menu does not reopen; back at the console.)
        # Keyboard path to the detail canvas, then wheel-scroll it.
        pos = s.find_text_last("nightly review")
        s.mouse(0, pos[0] + 5, pos[1] + 1, settle=0.3)
        s.send("\r", settle=1.0)
        s.snap("06-detail-canvas")
        s.mouse(65, 40, 20)
        s.mouse(65, 40, 21)
        s.snap("07-detail-scrolled")
        s.send("\x1b", settle=0.5)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
