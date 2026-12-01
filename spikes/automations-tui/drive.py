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
        self.typefile.close()
        print(f"exit status: {self.proc.poll()}")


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
        # v2: chips degrade by width; console stays honest at 40 cols.
        s = Session("narrow")
        s.set_size(70, 24)
        s.pump(1.5)
        s.snap("01-w70-console")
        s.set_size(48, 24)
        s.pump(0.6)
        s.snap("02-w48-console")
        s.set_size(40, 20)
        s.pump(0.6)
        s.snap("03-w40-console")
        s.set_size(120, 32)
        s.pump(0.6)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # v2 §5: click row selects, wheel scrolls, chip clicks open
        # menus, modal rows are clickable.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Click the 2nd task row (header=1, controls=2, list starts ~3).
        s.send("\x1b[<0;10;5M\x1b[<0;10;5m", settle=0.4)
        s.snap("02-after-row-click")
        # Wheel down moves the selection.
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.snap("03-after-wheel")
        # Click the [ actions ] chip — right side of the header row.
        s.send("a", settle=0.4)  # keyboard first to learn the menu
        s.snap("04-actions-menu")
        s.send("\x1b", settle=0.3)
        # Click a menu row directly: reopen via 'a', click 2nd item.
        s.send("a", settle=0.4)
        s.send("\x1b[<0;30;10M\x1b[<0;30;10m", settle=0.4)
        s.snap("05-after-menu-click")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
