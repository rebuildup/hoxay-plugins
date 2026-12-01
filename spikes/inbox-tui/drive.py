#!/usr/bin/env python3
"""PTY driver for the rebuildup.inbox native TUI (Issue #291 visual evidence).

Spawns `plugins/inbox/bin/inbox tui` under a real PTY, sends keystrokes,
and snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by INBOX_TUI_SOCKET so
the TUI targets the isolated verification session (never the live one).
XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_DATA_HOME pass through unchanged so
the caller pins the isolated herdr/plugin dirs.

Usage:
  INBOX_TUI_SOCKET=/path/to/herdr.sock \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/inbox-tui/drive.py [scenario]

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
BIN = os.environ.get("INBOX_TUI_BIN", os.path.join(REPO, "plugins", "inbox", "bin", "inbox"))
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("INBOX_TUI_SOCKET")
    if not socket_path:
        sys.exit("INBOX_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui"], stdin=slave, stdout=slave, stderr=slave,
            env=child_env(), close_fds=True,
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
        s = Session("main")
        s.pump(0.8)
        s.snap("01-list")
        s.send("j")
        s.snap("02-selected")
        s.send("\r")
        s.pump(0.3)
        s.snap("03-detail")
        s.send("\x1b", settle=0.2)  # Esc: detail overlay back to main
        # '/' filter: type a cwd fragment that narrows to one item.
        query = "np291-b"
        s.send("/")
        s.send(query, settle=0.1)
        s.snap("04-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("05-filtered")
        # Clear the filter: '/' reopens draft prefilled, backspace it out.
        s.send("/")
        for _ in range(len(query)):
            s.send("\x7f", settle=0.02)
        s.send("\r", settle=0.3)
        s.snap("06-filter-cleared")
        # Scope cycle: inbox → all → hidden → attention.
        s.send("f", settle=0.3)
        s.snap("06b-scope-all")
        s.send("f", settle=0.3)
        s.snap("06c-scope-hidden")
        s.send("f", settle=0.3)
        s.send("f", settle=0.3)  # back to inbox
        # Help overlay.
        s.send("?")
        s.pump(0.3)
        s.snap("07-help")
        s.send("q", settle=0.2)
        # Confirm-gated pane mutation: settle the cursor item (it leaves
        # the inbox scope, so the refreshed list visibly shrinks).
        s.send("s", settle=0.5)
        s.snap("08-confirm-settle")
        s.send("y", settle=0.8)
        s.snap("09-after-settle")
        # Snooze prompt (draft "+30m"), then Esc-cancel.
        s.send("n", settle=0.3)
        s.snap("10-snooze-prompt")
        s.send("\x1b", settle=0.2)
        # Confirm-gated session mutation: reconcile.
        s.send("c", settle=0.4)
        s.snap("11-confirm-reconcile")
        s.send("y", settle=0.8)
        s.snap("12-after-reconcile")
        # Transitions overlay.
        s.send("t", settle=0.5)
        s.snap("13-transitions")
        s.send("q", settle=0.2)
        s.quit()

    elif sc == "panel":
        # tui-surfaces/v1 wide layout: docked context panel, Tab focus,
        # expanded detail, modal overlays.
        s = Session("panel")
        s.pump(0.8)
        s.snap("01-docked")
        s.send("\t")  # Tab → focus context panel
        s.snap("02-context-focus")
        s.send("j")   # scroll context down one line
        s.pump(0.2)
        s.snap("03-context-scrolled")
        s.send("\t")  # back to list focus
        s.send("j")
        s.send("\r")  # Enter → expanded item detail
        s.pump(0.3)
        s.snap("04-expanded-detail")
        s.send("\x1b", settle=0.2)  # Esc → back to panels
        s.send("?")
        s.pump(0.3)
        s.snap("05-help-overlay")
        s.send("\x1b", settle=0.2)
        s.send("s", settle=0.5)   # settle verb → confirm overlay
        s.snap("06-confirm-overlay")
        s.send("\x1b", settle=0.2)  # Esc cancels — no mutation
        s.send("t", settle=0.5)   # transitions → expanded view
        s.snap("07-expanded-transitions")
        s.send("\x1b", settle=0.2)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the breakpoint the context panel
        # collapses to an on-demand sheet; resize restores docking.
        s = Session("narrow")
        s.set_size(70, 30)
        s.pump(0.8)
        s.snap("01-narrow-no-sheet")
        s.send("\t")  # Tab → open context sheet
        s.pump(0.3)
        s.snap("02-narrow-sheet")
        s.send("\x1b", settle=0.2)  # Esc → close sheet
        s.snap("03-narrow-sheet-closed")
        s.set_size(110, 30)  # widen → docked context returns
        s.pump(0.5)
        s.snap("04-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: SGR mouse — click selects, wheel scrolls,
        # click on context panel focuses it.
        s = Session("mouse")
        s.pump(0.8)
        s.snap("01-before-click")
        # Click row 3 of the primary list (inner y≈2, x≈10; 1-based).
        s.send("\x1b[<0;10;4M\x1b[<0;10;4m", settle=0.3)
        s.snap("02-after-click-row3")
        # Wheel down twice → selection moves down.
        s.send("\x1b[<65;10;6M", settle=0.2)
        s.send("\x1b[<65;10;6M", settle=0.2)
        s.snap("03-after-wheel")
        # Click inside the docked context panel (right side, x≈90).
        s.send("\x1b[<0;90;6M\x1b[<0;90;6m", settle=0.3)
        s.snap("04-context-focused")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
