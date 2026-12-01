#!/usr/bin/env python3
"""PTY driver for the rebuildup.usage native TUI (Issue #294 visual evidence).

Spawns `plugins/usage/bin/usage tui` under a real PTY, sends keystrokes,
and snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by USAGE_TUI_SOCKET so
the TUI targets the isolated verification session (never the live one).
XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_DATA_HOME pass through unchanged so
the caller pins the isolated herdr/plugin dirs; HERDR_PLUGIN_STATE_DIR
may be set to point the plugin state at a seeded fixture copy. The
conversations index is resolved through the usual chain
(--conversations-root is not a TUI flag; use
HERDR_USAGE_CONVERSATIONS_ROOT / _STATE_DIR env overrides).

Usage:
  USAGE_TUI_SOCKET=/path/to/herdr.sock \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/usage-tui/drive.py [scenario]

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
BIN = os.environ.get(
    "USAGE_TUI_BIN", os.path.join(REPO, "plugins", "usage", "bin", "usage")
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 120, 36


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("USAGE_TUI_SOCKET")
    if not socket_path:
        sys.exit("USAGE_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    env["TERM"] = "xterm-256color"
    # Usage-specific overrides the caller may pin (fixture conversations
    # index, isolated plugin state). HERDR_-prefixed, so re-added after
    # the scrub.
    for key in (
        "HERDR_USAGE_CONVERSATIONS_ROOT",
        "HERDR_USAGE_CONVERSATIONS_STATE_DIR",
        "HERDR_USAGE_CONVERSATIONS_CONFIG_DIR",
        "HERDR_PLUGIN_STATE_DIR",
        "HERDR_PLUGIN_CONFIG_DIR",
    ):
        if os.environ.get(key):
            env[key] = os.environ[key]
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
        s.pump(1.5)  # boot: report picker renders immediately
        s.snap("01-reports-panels")
        # reports picker: context card follows the selection.
        s.send("j")
        s.snap("02-selection-moved")
        s.send("\t")  # Tab → context focus
        s.snap("03-context-focus")
        s.send("\t")  # back to primary
        # usage report: expanded text view.
        s.send("k")  # back to `usage`
        s.send("\r", settle=0.1)
        s.pump(4.0)  # first usage load (conversations export)
        s.snap("04-usage-expanded")
        s.send("j")
        s.snap("05-usage-scrolled")
        s.send("\x1b", settle=0.4)  # back to reports panels
        # breakdown picker + rows are panel surfaces too.
        s.send("b")  # unreachable here (reports screen); noop guard
        s.send("\r", settle=0.1)  # reopen usage? cursor rests on usage
        s.pump(2.0)
        s.send("b", settle=0.5)
        s.snap("06-breakdowns-panels")
        s.send("\r", settle=0.4)  # first dimension (by_provider)
        s.snap("07-breakdown-rows-panels")
        s.send("\t")
        s.send("j", settle=0.2)  # context scroll inside the row card
        s.send("j", settle=0.2)
        s.snap("08-context-scrolled")
        s.send("\x1b", settle=0.3)  # unfocus context
        s.send("\r", settle=0.4)  # first row → JSON detail (expanded)
        s.snap("09-detail-expanded")
        # Stack is Reports → Report(usage) → Select(breakdowns) →
        # Select(rows) → Detail (Choose keeps the select on the stack):
        # four Esc land back on the reports picker.
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.4)
        # quota report: list-mode panels (providers + hub accounts).
        s.send("j")
        s.send("\r", settle=0.1)
        s.pump(6.0)  # quota fetch (direct providers + hubs)
        s.snap("10-quota-panels")
        s.send("j")
        s.snap("11-quota-selection")
        s.send("\t")
        s.send("j", settle=0.2)
        s.send("j", settle=0.2)
        s.snap("12-quota-context")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.4)  # back to reports
        # divergence report: cursor rests on quota; j → cost, j → divergence.
        s.send("j")
        s.send("\r", settle=0.1)
        s.pump(6.0)  # cost: usage + pricing fetch
        s.snap("13-cost-expanded")
        s.send("\x1b", settle=0.4)
        s.send("j")
        s.send("\r", settle=0.1)
        s.pump(6.0)
        s.snap("14-divergence-panels")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.4)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the 92-col breakpoint the context
        # panel collapses to an on-demand sheet toggled by Tab.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(1.5)
        s.snap("01-narrow-primary-only")
        s.send("\t", settle=0.3)  # Tab → context sheet opens
        s.snap("02-narrow-sheet-open")
        s.send("\t", settle=0.3)  # close sheet
        # quota list panels carry a long JSON context card — ideal for
        # sheet scrolling.
        s.send("j", settle=0.2)   # reports cursor → quota
        s.send("\r", settle=0.1)
        s.pump(6.0)  # quota fetch
        s.snap("03-narrow-quota-primary")
        s.send("j", settle=0.2)   # select codex — its card overflows the sheet
        s.send("\t", settle=0.3)  # sheet opens
        s.snap("04-narrow-sheet-open")
        s.send("j", settle=0.2)
        s.send("j", settle=0.2)
        s.send("j", settle=0.2)
        s.snap("05-sheet-scrolled")
        s.send("\x1b", settle=0.3)  # close sheet
        s.send("\x1b", settle=0.3)  # → reports
        s.set_size(COLS, ROWS)
        s.pump(1.0)
        s.snap("06-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        s = Session("mouse")
        s.pump(1.5)
        # SGR mouse coords are 1-based. Reports items sit at 0-based
        # rows 2-5 (header 0, border 1): send row 4 → `quota` (index 1).
        s.mouse(0, 10, 4, settle=0.3)
        s.snap("01-reports-click")
        s.send("\r", settle=0.1)
        s.pump(6.0)  # quota panels (list mode, long JSON context cards)
        # Quota items sit at 0-based rows 3-5 (cache header line is
        # chrome): send row 5 → `codex` (index 1).
        s.mouse(0, 10, 5, settle=0.3)
        s.snap("02-after-row-click")
        s.mouse(65, 10, 5, settle=0.3)  # wheel on primary → sel +1
        s.snap("03-after-primary-wheel")
        s.mouse(0, 110, 11, settle=0.3)  # click context panel → focus ctx
        s.snap("04-context-focused")
        s.mouse(65, 110, 11, settle=0.3)  # wheel → context scroll
        s.snap("05-context-scrolled")
        s.send("\x1b", settle=0.3)  # unfocus context
        s.send("\x1b", settle=0.4)  # back to reports
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
