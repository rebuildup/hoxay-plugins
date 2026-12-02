#!/usr/bin/env python3
"""PTY driver for the rebuildup.projects SCRIPTS panel-centric TUI
(Issue #413 evidence).

Spawns `projects tui-scripts main` under a real PTY against the same
scratch registry/config as spikes/projects-tui (state: 3 projects;
config: defaultScripts ×4; state: runs.json with 3 run records + one
log file). Sends keystrokes and snapshots the screen via pyte.

No herdr socket is required: `list --all`, `scripts list`,
`scripts results`, and `scripts logs` are file-backed reads/writes;
`capability` fails closed so mutations stay gated (confirm dialogs
still open — accept is never tested).

Usage:
  /tmp/pyte-venv/bin/python spikes/projects-scripts-tui/drive.py [scenario]

  PROJECTS_TUI_BIN overrides the binary (default: a locally built
target/release/projects).
  PROJECTS_TUI_STATE / PROJECTS_TUI_CONFIG override the scratch dirs
  (defaults: /tmp/projects-tui-state, /tmp/projects-tui-config).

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
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui-scripts", "main"],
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
        # `q` steps back (sheet → unfocus → pop) before quitting, so
        # send it a few times until the process exits.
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
        s = Session("main")
        s.pump(2.5)  # `list --all` loads on a worker thread
        s.snap("01-target-console")
        s.send("j")
        s.snap("02-selection-moved")
        # Enter on alpha → script list console.
        s.send("\r", settle=1.2)
        s.snap("03-script-list-console")
        s.send("j")
        s.snap("04-script-selection")
        # Enter → expanded script detail (Paged).
        s.send("\r", settle=0.8)
        s.snap("05-script-detail-expanded")
        s.send("\x1b", settle=0.5)  # Esc → back to script list
        # x → run confirm overlay (never accepted).
        s.send("x", settle=0.5)
        s.snap("06-run-confirm-overlay")
        s.send("\x1b", settle=0.4)
        # R → runs view for this target.
        s.send("R", settle=1.2)
        s.snap("07-runs-console")
        s.send("\r", settle=1.0)  # open first run → expanded detail
        s.snap("08-run-detail-expanded")
        s.send("l", settle=1.2)  # logs → expanded paged view
        s.snap("09-run-logs-expanded")
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.quit()

    elif sc == "allruns":
        # Target picker → 'all runs' → runs across projects.
        s = Session("allruns")
        s.pump(6.0)
        s.send("j", settle=0.4)
        s.send("j", settle=0.4)
        s.send("j", settle=0.4)
        s.send("j", settle=0.4)  # → all runs (cursor wraps)
        s.snap("01-allruns-selected")
        s.send("\r", settle=1.2)
        s.snap("02-runs-console")
        s.send("j")
        s.snap("03-run-selection")
        s.quit()

    elif sc == "overlay":
        # Repo-path prompt overlay over the suspended console.
        s = Session("overlay")
        s.pump(2.5)
        s.send("j", settle=0.4)
        s.send("j", settle=0.4)
        s.send("j", settle=0.4)  # repo path…
        s.send("\r", settle=0.5)
        s.snap("01-repopath-prompt")
        s.send("/tmp/repos/typed", settle=0.2)
        s.snap("02-prompt-draft")
        s.send("\x1b", settle=0.3)  # cancel — nothing submitted
        s.snap("03-after-cancel")
        s.quit()

    elif sc == "narrow":
        # v2: console stays single-column at narrow widths; chips
        # clip honestly, overlays go full-width.
        s = Session("narrow")
        s.set_size(70, 14)
        s.pump(2.5)
        s.snap("01-narrow-console")
        s.send("j", settle=0.2)
        s.send("\r", settle=1.2)
        s.snap("02-narrow-script-list")
        s.send("\x1b", settle=0.4)
        s.set_size(120, 32)
        s.pump(0.5)
        s.snap("03-wide-console")
        s.quit()

    elif sc == "mouse":
        # v2 §5: click selects rows, wheel scrolls, chip/button clicks
        # hit the same actions as keys.
        s = Session("mouse")
        s.pump(2.5)
        s.snap("01-target-console")
        # Item rows start at SGR row 4 (title=1, chips=2, summary=3).
        s.mouse(10, 5)  # second target row
        s.snap("02-after-row-click")
        s.wheel(10, 8)
        s.snap("03-after-wheel")
        # Enter → beta script list (single-repo target).
        s.send("\r", settle=1.0)
        s.pump(0.8)
        s.snap("04-script-list")
        s.mouse(10, 4)  # first script row
        s.send("\r", settle=0.8)
        s.pump(0.6)
        s.snap("05-script-detail")
        s.wheel(60, 20)
        s.snap("06-detail-scrolled")
        # Still on run detail: click the [ logs ] chip (row 2,
        # ~col 13) — same action as the `l` key.
        s.mouse(13, 2)
        s.pump(1.2)
        s.snap("07-logs-via-chip")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
