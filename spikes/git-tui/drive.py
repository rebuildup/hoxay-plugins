#!/usr/bin/env python3
"""PTY driver for the rebuildup.git panel-centric TUI (Issue #397 evidence).

Spawns `git tui --cwd <repo>` under a real PTY, sends keystrokes, and
snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The git main surface pins a repo via --cwd; no herdr socket or pane is
required for the read paths exercised here. The child env is still
scrubbed of every ambient HERDR_* variable for hygiene.

Usage:
  GIT_TUI_REPO=/path/to/repo /tmp/pyte-venv/bin/python spikes/git-tui/drive.py [scenario]

  GIT_TUI_BIN overrides the binary (default: a locally built
  target/release/git; plugins/git/bin/git is the freshness-gated
  launcher and also works).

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
REPO_ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
BIN = os.environ.get(
    "GIT_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "git")
)
REPO = os.environ.get("GIT_TUI_REPO", "/tmp/git-tui-repo")
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 110, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui", "--cwd", REPO],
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
        print(f"--- {self.name}/{label} (bg_rows={marked}) ---")
        for line in lines:
            print(line)

    def quit(self, settle=0.4):
        # `q` steps back (sheet → unfocus → pop) before quitting, so
        # send it a few times until the process exits.
        for _ in range(4):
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
        self.typefile.close()
        print(f"exit status: {self.proc.poll()}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # v2 operations console: state strip + section tabs + direct
        # elements (chips, fields, menus, overlays).
        s = Session("main")
        s.pump(1.5)
        s.snap("01-changes")
        s.send("2", settle=0.5)
        s.snap("02-commit-section")
        s.send("3", settle=0.7)
        s.snap("03-history")
        s.send("\r", settle=0.9)  # open commit pager
        s.snap("04-commit-pager")
        s.send("\x1b", settle=0.4)
        s.send("4", settle=0.5)
        s.snap("05-compare")
        s.send("5", settle=0.7)
        s.snap("06-sync")
        s.send("1", settle=0.4)
        s.send("?", settle=0.3)
        s.snap("07-help")
        s.send("\x1b", settle=0.2)
        s.quit()

    elif sc == "mutations":
        # Confirm-gated mutations end to end: stage all -> commit.
        s = Session("mutations")
        s.pump(1.5)
        s.send("a", settle=0.5)   # stage all -> confirm overlay
        s.snap("01-stage-confirm")
        s.send("y", settle=0.9)
        s.snap("02-staged")
        s.send("2", settle=0.4)
        s.send("i", settle=0.2)
        s.send("wip", settle=0.2)
        s.send("\x1b", settle=0.2)
        s.send("c", settle=0.5)   # commit -> confirm overlay
        s.snap("03-commit-confirm")
        s.send("y", settle=1.0)
        s.snap("04-committed")
        s.quit()

    elif sc == "fields":
        # Inline field editing: compare base + history filter.
        s = Session("fields")
        s.pump(1.5)
        s.send("4", settle=0.5)
        s.send("b", settle=0.2)   # focus base field
        s.send("HEAD~0", settle=0.2)
        s.send("\x1b", settle=0.2)
        s.send("c", settle=1.2)   # run compare -> pager
        s.snap("01-compare-pager")
        s.send("b", settle=0.4)   # rebase prompt inside pager
        s.snap("02-rebase-prompt")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("3", settle=0.5)
        s.send("/", settle=0.2)
        s.send("initial", settle=0.3)
        s.send("\x1b", settle=0.2)
        s.snap("03-history-filtered")
        s.quit()

    elif sc == "mouse":
        # SGR mouse: tab click, row click, chip click, overlay buttons.
        s = Session("mouse")
        s.pump(1.5)
        s.send("\x1b[<0;19;3M\x1b[<0;19;3m", settle=0.5)  # history tab
        s.snap("01-tab-click")
        s.send("\x1b[<0;10;5M\x1b[<0;10;5m", settle=0.9)  # commit row -> pager
        s.snap("02-row-click-pager")
        s.send("\x1b", settle=0.4)
        s.send("\x1b[<0;3;3M\x1b[<0;3;3m", settle=0.4)   # changes tab
        # click the [diff] chip on the first file row (locate it on screen)
        for i, ln in enumerate(s.screen.display):
            j = ln.find("[ diff ]")
            if j >= 0:
                col = j + 3  # SGR is 1-based; aim inside the chip
                s.send(f"\x1b[<0;{col};{i+1}M\x1b[<0;{col};{i+1}m", settle=0.9)
                break
        s.snap("03-file-chip-diff")
        s.send("\x1b", settle=0.4)
        s.send("a", settle=0.4)   # keyboard stage-all -> confirm
        s.snap("04-confirm")
        # click [y] confirm: buttons row is SGR row 19, [y] spans cols 25-35
        s.send("\x1b[<0;26;19M\x1b[<0;26;19m", settle=0.9)
        s.snap("05-after-confirm-click")
        s.quit()

    elif sc == "narrow":
        # v2 §6 width modes: abbreviated tabs <56, clipped rows.
        s = Session("narrow")
        s.set_size(70, 24)
        s.pump(1.2)
        s.snap("01-w70")
        s.send("5", settle=0.6)
        s.snap("02-w70-sync")
        s.set_size(48, 20)
        s.pump(0.5)
        s.snap("03-w48")
        s.set_size(40, 18)
        s.pump(0.5)
        s.snap("04-w40")
        s.set_size(110, 32)
        s.pump(0.5)
        s.snap("05-wide-again")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
