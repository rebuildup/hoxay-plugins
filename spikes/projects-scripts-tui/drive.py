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
        s.snap("01-target-panels")
        s.send("j")
        s.snap("02-selection-moved")
        # Tab → context focus; j/k now scroll the context card.
        s.send("\t", settle=0.2)
        s.snap("03-context-focus")
        s.send("j", settle=0.2)
        s.snap("04-context-scrolled")
        s.send("\t", settle=0.2)
        # Enter on alpha → script list (panels).
        s.send("\r", settle=1.2)
        s.snap("05-script-list-panels")
        s.send("j")
        s.snap("06-script-selection")
        # Enter → expanded script detail (Paged).
        s.send("\r", settle=0.8)
        s.snap("07-script-detail-expanded")
        s.send("\x1b", settle=0.5)  # Esc → back to script list
        # x → run confirm overlay (never accepted).
        s.send("x", settle=0.5)
        s.snap("08-run-confirm-overlay")
        s.send("\x1b", settle=0.4)
        # R → runs view for this target (panels).
        s.send("R", settle=1.2)
        s.snap("09-runs-panels")
        s.send("\r", settle=1.0)  # open first run → expanded detail
        s.snap("10-run-detail-expanded")
        s.send("l", settle=1.2)  # logs → expanded paged view
        s.snap("11-run-logs-expanded")
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.quit()

    elif sc == "allruns":
        # Target picker → 'all runs' → runs across projects.
        s = Session("allruns")
        s.pump(6.0)  # wait out the `list --all` task (keys are swallowed while busy)
        s.send("j", settle=0.4)  # alpha → beta
        s.send("j", settle=0.4)  # → gamma (archived)
        s.send("j", settle=0.4)  # → repo path…
        s.send("j", settle=0.4)  # → all runs (cursor wraps — 4 moves, not 5)
        s.snap("01-allruns-selected")
        s.send("\r", settle=1.2)
        s.snap("02-runs-panels")
        s.send("j")
        s.snap("03-run-selection")
        s.quit()

    elif sc == "overlay":
        # Repo-path prompt overlay over the suspended target panels.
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
        # tui-surfaces/v1 §6: below the breakpoint the context panel
        # collapses to an on-demand sheet; widening restores docking.
        s = Session("narrow")
        s.set_size(70, 14)
        s.pump(2.5)
        s.snap("01-narrow-no-sheet")
        s.send("\t")  # Tab → open context sheet
        s.pump(0.3)
        s.snap("02-narrow-sheet")
        s.send("j", settle=0.2)  # scroll sheet content
        s.snap("03-narrow-sheet-scrolled")
        s.send("\x1b", settle=0.2)  # Esc → close sheet
        s.snap("04-narrow-sheet-closed")
        s.set_size(120, 32)  # widen → docked context returns
        s.pump(0.5)
        s.snap("05-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: SGR mouse — click selects, wheel scrolls,
        # click on context panel focuses it.
        s = Session("mouse")
        s.pump(2.5)
        s.snap("01-before-click")
        # Click the second item row (beta) of the primary list.
        # primary_inner starts at screen row 1 (border), items at row 2
        # (0-based) → SGR row 3 = first item; row 4 = second item.
        s.mouse(10, 4)
        s.snap("02-after-click-row2")
        # Wheel down → selection moves down.
        s.wheel(10, 6)
        s.snap("03-after-wheel")
        # Click inside the docked context panel (right side, x≈110).
        s.mouse(110, 8)
        s.snap("04-context-focused")
        s.send("\x1b", settle=0.2)  # unfocus
        # Click the beta row (single-repo → straight to script list;
        # alpha is multi-repo and would open the repo picker).
        s.mouse(10, 4)
        s.send("\r", settle=1.0)  # beta → script list
        s.pump(0.8)
        s.snap("05-script-list")
        s.mouse(10, 4)  # second script
        s.send("\r", settle=0.8)
        s.pump(0.6)
        s.snap("06-script-detail-expanded")
        s.wheel(60, 20)  # wheel down on expanded view
        s.snap("07-detail-scrolled")
        s.send("\x1b", settle=0.2)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
