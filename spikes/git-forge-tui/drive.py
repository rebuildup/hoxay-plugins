#!/usr/bin/env python3
"""PTY driver for the rebuildup.git forge TUI (Issue #412 panel evidence).

Spawns `git tui forge` under a real PTY, sends keystrokes, and
snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The forge surface pins a herdr pane (HERDR_TUI_PANE_ID) whose cwd
resolves the repo; `gh` calls are served by spikes/git-tui/gh-stub
(canned JSON, no network/token). The child env is scrubbed of every
ambient HERDR_* variable, then the isolated-session socket, pane pin,
and stub PATH are re-applied.

Usage:
  /tmp/pyte-venv/bin/python spikes/git-forge-tui/drive.py [scenario]

  GIT_FORGE_BIN overrides the binary (default: a locally built
  target/release/git).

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
    "GIT_FORGE_BIN", os.path.join(REPO_ROOT, "target", "release", "git")
)
GH_STUB = os.path.join(REPO_ROOT, "spikes", "git-tui", "gh-stub")
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 110, 32
SOCKET = "/tmp/herdr-iso-tui394/xdg-config/herdr/sessions/tui394/herdr.sock"
PANE = "w1:p5"  # tab created with cwd=/Users/rebui/work/herdr-plugin
HERDR_BIN = "/Users/rebui/.local/share/mise/installs/herdr/0.9.5/herdr"


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    env["PATH"] = GH_STUB + os.pathsep + env.get("PATH", "")
    env["HERDR_SOCKET_PATH"] = SOCKET
    env["HERDR_BIN_PATH"] = HERDR_BIN
    env["HERDR_TUI_PANE_ID"] = PANE
    return env


class Session:
    def __init__(self, name, cols=COLS, rows=ROWS):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(cols, rows)
        self.proc = subprocess.Popen(
            [BIN, "tui", "forge"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=child_env(),
            close_fds=True,
        )
        os.close(slave)
        self.screen = pyte.Screen(cols, rows)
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

    def mouse(self, col, row):
        # SGR left click: press+release (coords are 1-based).
        self.send(f"\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m", settle=0.3)

    def wheel(self, col, row, down=True):
        # SGR wheel: press-only, 64=up / 65=down (coords 1-based).
        code = 65 if down else 64
        self.send(f"\x1b[<{code};{col};{row}M", settle=0.2)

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
        # `q`/Esc steps back (sheet → unfocus → pop) before quitting,
        # so send a few until the process exits.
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
        self.typefile.close()
        print(f"exit status: {self.proc.poll()}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # tui-surfaces/v1: Home picker + docked context panels, PR
        # list panels, expanded PR detail, comments list, and a
        # confirm-gated mutation flow rendered as overlays.
        s = Session("main")
        s.pump(2.0)  # capability + pane resolve
        s.snap("01-home-panels")
        s.send("\r", settle=1.0)  # Enter "Pull requests" → pr list
        s.snap("02-pr-list-panels")
        s.send("j", settle=0.3)
        s.snap("03-selection-moved")
        s.send("\t", settle=0.3)  # Tab → context focus
        s.snap("04-context-focus")
        s.send("\x1b", settle=0.3)  # Esc → back to primary
        # '/' filter inside the primary panel.
        s.send("/", settle=0.2)
        s.send("rust", settle=0.2)
        s.snap("05-filter-draft")
        s.send("\r", settle=0.5)
        s.snap("06-filtered")
        # Clear the committed filter: '/' reopens the draft seeded with
        # the committed value; backspace it away and commit empty.
        s.send("/", settle=0.2)
        s.send("\x7f\x7f\x7f\x7f", settle=0.2)
        s.send("\r", settle=0.8)
        s.snap("07-filter-cleared")
        # Enter → expanded PR detail view.
        s.send("\r", settle=0.8)
        s.pump(0.8)
        s.snap("08-pr-detail-expanded")
        # 'c' → comments list panels (pushed over detail).
        s.send("c", settle=1.0)
        s.snap("09-comments-panels")
        s.send("\x1b", settle=0.4)  # back to PR detail
        s.send("\x1b", settle=0.4)  # back to PR list
        # Re-open the detail and start the comment flow → prompt and
        # confirm overlays (gh-stub answers; Esc cancels before apply).
        s.send("\r", settle=0.8)
        s.pump(0.8)
        s.send("m", settle=0.5)
        s.send("hello from panel tui", settle=0.3)
        s.snap("10-comment-prompt-overlay")
        s.send("\r", settle=0.6)  # submit → confirm overlay
        s.snap("11-comment-confirm-overlay")
        s.send("\x1b", settle=0.4)  # cancel — nothing mutates
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the 92-col breakpoint the context
        # panel collapses to an on-demand sheet toggled by Tab.
        s = Session("narrow", cols=70, rows=16)
        s.pump(2.0)
        s.snap("01-narrow-home")
        s.send("\r", settle=1.0)  # open PR list
        s.pump(0.8)
        s.snap("02-narrow-pr-list")
        s.send("\t", settle=0.3)  # Tab → context sheet opens
        s.snap("03-sheet-open")
        s.send("j", settle=0.2)  # scroll inside the sheet
        s.send("j", settle=0.2)
        s.snap("04-sheet-scrolled")
        s.send("\x1b", settle=0.3)  # Esc → close sheet
        s.snap("05-sheet-closed")
        s.set_size(COLS, ROWS)  # widen → docked context again
        s.pump(0.8)
        s.snap("06-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: click selects rows / focuses context,
        # wheel scrolls the focused panel or expanded view.
        s = Session("mouse")
        s.pump(2.0)
        s.send("\r", settle=1.0)  # open PR list
        s.pump(0.8)
        s.snap("01-pr-list")
        # primary_inner ≈ x2..71, y3..29 at 110x32 (1-based SGR rows);
        # click the second item row → selects #8.
        s.mouse(10, 4)
        s.snap("02-after-click-row2")
        # wheel up over primary → cursor nudge back to #7
        s.wheel(10, 6, down=False)
        s.snap("03-after-wheel")
        # click inside the docked context panel (x>=74) → context focus
        s.mouse(95, 10)
        s.snap("04-context-focused")
        s.send("\x1b", settle=0.2)  # unfocus
        # click a valid primary row then open its detail; wheel scrolls.
        s.mouse(10, 3)
        s.send("\r", settle=0.8)
        s.pump(0.8)
        s.snap("05-detail-expanded")
        s.wheel(60, 25)  # wheel down → detail scroll
        s.snap("06-detail-scrolled")
        s.send("\x1b", settle=0.2)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
