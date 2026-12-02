#!/usr/bin/env python3
"""PTY driver for the rebuildup.secrets native TUI (Issue #407 panel evidence).

Spawns `plugins/artifacts/bin/artifacts tui` under a real PTY, sends
keystrokes/mouse events, and snapshots the screen via pyte at each step.
Produces evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

The child env is scrubbed of every ambient HERDR_* variable, then
HERDR_SOCKET_PATH is pinned to the socket named by SECRETS_TUI_SOCKET
and HERDR_PLUGIN_STATE_DIR to the seeded state dir so the TUI targets
the isolated verification session and fixture records (never the live
ones).

Usage:
  SECRETS_TUI_SOCKET=/path/to/herdr.sock \
  SECRETS_TUI_STATE=/path/to/state-dir \
  XDG_CONFIG_HOME=... XDG_STATE_HOME=... XDG_DATA_HOME=... \
  /tmp/pyte-venv/bin/python spikes/artifacts-tui/drive.py [scenario]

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
    "SECRETS_TUI_BIN",
    os.path.join(REPO, "plugins", "secrets", "bin", "secrets"),
)
EV = os.path.join(HERE, "evidence")
COLS, ROWS = 100, 30


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("SECRETS_TUI_SOCKET")
    if not socket_path:
        sys.exit("SECRETS_TUI_SOCKET is required (isolated herdr session socket)")
    env["HERDR_SOCKET_PATH"] = socket_path
    state_dir = os.environ.get("SECRETS_TUI_STATE")
    if state_dir:
        env["HERDR_PLUGIN_STATE_DIR"] = state_dir
    config_dir = os.environ.get("SECRETS_TUI_CONFIG")
    if config_dir:
        env["HERDR_PLUGIN_CONFIG_DIR"] = config_dir
    env["TERM"] = "xterm-256color"
    return env


class Session:
    def __init__(self, name, cols=COLS, rows=ROWS):
        self.name = name
        self.cols, self.rows = cols, rows
        self.master, slave = pty.openpty()
        self.set_size(cols, rows)
        self.proc = subprocess.Popen(
            [BIN, "tui", "main"], stdin=slave, stdout=slave, stderr=slave,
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
        # tui-surfaces/v2: header action chips, summary row, hit-region
        # binding rows, `/` filter, expanded detail/help overlays,
        # clickable modal overlays (select picker / confirm).
        s = Session("main")
        s.pump(1.5)  # boot: config + capability load
        s.snap("01-console")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("/", settle=0.2)
        s.send("api", settle=0.2)
        s.snap("03-filter-draft")
        s.send("\r", settle=0.3)
        s.snap("04-filtered")
        # Enter → expanded binding detail overlay (filter stays committed).
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-detail-expanded")
        s.send("\x1b", settle=0.3)  # back to console
        # 'r' resolve → pick-bindings select modal over the console.
        s.send("r", settle=0.6)
        s.snap("06-select-modal")
        s.send("\x1b", settle=0.3)
        # 'w' init config → pick-bindings modal; pick one, jump to
        # "done", reach the confirm modal with clickable buttons.
        s.send("w", settle=0.6)
        s.snap("07-config-pick")
        s.send("\r", settle=0.4)   # pick api-token
        s.send("\x1b[F", settle=0.2)  # End → last item (done/cancel)
        s.send("\r", settle=0.5)   # activate last item (done/cancel)
        s.pump(0.5)
        s.snap("08-confirm-or-next")
        s.send("\x1b", settle=0.3)  # cancel confirm → console
        # '?' → help expanded overlay.
        s.send("?", settle=0.4)
        s.snap("09-help-expanded")
        s.send("\x1b", settle=0.3)
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v2 §4: narrow widths drop the least important
        # chips first; refresh survives longest.
        s = Session("narrow", cols=56, rows=14)
        s.pump(1.5)
        s.snap("01-narrow-56")
        s.set_size(44, 12)
        s.pump(0.6)
        s.snap("02-narrow-44")
        s.send("j", settle=0.2)
        s.snap("03-narrow-nav")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v2 §5: click selects rows / activates chips,
        # wheel scrolls the expanded view or nudges the selection.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-before-click")
        # item rows start at screen y5 (SGR row 6); click db-password
        # (filtered pos 2 → screen y7 → SGR row 8).
        s.mouse(0, 10, 8)
        s.snap("02-after-click-row")
        s.mouse(65, 12, 10)  # wheel down → cursor nudge
        s.snap("03-after-wheel")
        # click the capability chip (header row, col ~70) → pick modal.
        s.mouse(0, 70, 1)
        s.pump(0.6)
        s.snap("04-chip-modal")
        s.send("\x1b", settle=0.3)
        # click a valid row then Enter → detail; wheel scrolls it.
        s.mouse(0, 10, 8)
        s.send("\r", settle=0.5)
        s.pump(0.8)
        s.snap("05-detail-expanded")
        s.mouse(65, 90, 15)
        s.snap("06-detail-scrolled")
        s.send("\x1b", settle=0.2)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
