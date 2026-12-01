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
        # tui-surfaces/v2: sectioned console — tabs, fields, chips, menus.
        s = Session("main")
        s.pump(1.0)
        s.pump(5.0)  # first usage load
        s.snap("01-usage-console")
        s.send("j", settle=0.3)
        s.snap("02-usage-scrolled")
        s.send("b", settle=0.5)  # breakdown dimension menu
        s.snap("03-breakdown-menu")
        s.send("\r", settle=0.5)  # first dim → rows menu
        s.snap("04-breakdown-rows")
        s.send("\r", settle=0.5)  # first row → detail pager
        s.snap("05-detail")
        s.send("\x1b", settle=0.3)  # detail → console (menus consumed on choose)
        s.send("w", settle=0.5)  # window preset menu
        s.snap("06-window-menu")
        s.send("j", settle=0.2)
        s.send("\r", settle=0.5)  # pick last-7d → reload
        s.pump(3.0)
        s.snap("07-window-applied")
        s.send("p", settle=0.3)  # focus provider field
        s.send("codex", settle=0.3)
        s.snap("08-provider-draft")
        s.send("\r", settle=0.3)  # commit → reload
        s.pump(4.0)
        s.snap("09-provider-applied")
        s.send("2", settle=0.5)  # quota tab
        s.pump(8.0)  # quota fetch
        s.snap("10-quota")
        s.send("j", settle=0.3)
        s.snap("11-quota-selected")
        s.send("\r", settle=0.5)  # detail pager
        s.snap("12-quota-detail")
        s.send("\x1b", settle=0.3)
        s.send("3", settle=0.5)  # cost tab
        s.pump(6.0)
        s.snap("13-cost")
        s.send("4", settle=0.5)  # divergence tab
        s.pump(6.0)
        s.snap("14-divergence")
        s.send("1", settle=0.4)  # back to usage
        s.quit()

    elif sc == "narrow":
        # v2 §6 width modes: abbreviated chrome, clipped rows, no
        # partially-visible controls.
        s = Session("narrow", cols=70, rows=ROWS)
        s.pump(1.0)
        s.pump(5.0)
        s.snap("01-w70-usage")
        s.send("2", settle=0.5)
        s.pump(8.0)
        s.snap("02-w70-quota")
        s.set_size(48, 24)
        s.pump(0.8)
        s.snap("03-w48")
        s.set_size(40, 20)
        s.pump(0.8)
        s.snap("04-w40")
        s.set_size(120, 36)
        s.pump(0.8)
        s.snap("05-wide-again")
        s.quit()

    elif sc == "mouse":
        s = Session("mouse")
        s.pump(1.0)
        s.pump(5.0)
        s.snap("01-console")
        # Click the "quota" tab — tabs sit on strip row 2 (0-based),
        # "quota" is the 2nd tab ≈ col 10.
        s.mouse(0, 10, 2, settle=0.5)
        s.pump(8.0)
        s.snap("02-tab-click-quota")
        # Click first item row (body starts 0-based y=3 → SGR row 4).
        s.mouse(0, 10, 4, settle=0.6)
        s.snap("03-row-click-detail")
        s.send("\x1b", settle=0.3)
        # Wheel down moves the list selection.
        s.mouse(65, 10, 5, settle=0.3)
        s.snap("04-wheel")
        # Click the provider field (right side of strip row) then type.
        s.mouse(0, 100, 2, settle=0.3)
        s.send("claude", settle=0.3)
        s.snap("05-provider-edit")
        s.send("\r", settle=0.3)
        s.pump(4.0)
        s.snap("06-provider-applied")
        # Click [ reload ] chip on the state strip (top-right).
        s.mouse(0, 100, 1, settle=0.5)
        s.snap("07-reload-click")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
