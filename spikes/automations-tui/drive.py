#!/usr/bin/env python3
"""PTY driver for the rebuildup.automations panel-centric TUI (Issue #400 evidence).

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
        s = Session("main")
        # Shorter terminal so the context card overflows and its
        # scroll offset is observable.
        s.set_size(120, 18)
        s.pump(1.2)  # task list loads on a worker thread
        s.snap("01-docked-list")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("k")  # back to the first (longest-card) task
        s.pump(0.2)
        # Tab → context focus; j/k now scroll the context card.
        s.send("\t", settle=0.2)
        s.snap("03-context-focus")
        s.send("j", settle=0.2)
        s.send("j", settle=0.2)
        s.snap("04-context-scrolled")
        s.send("\t", settle=0.2)
        # Enter → expanded task detail.
        s.send("\r", settle=1.2)
        s.snap("05-expanded-detail")
        s.send("\x1b", settle=0.4)  # Esc → back to list
        s.snap("06-back-to-list")
        s.quit()

    elif sc == "subviews":
        # H → runs history (panels) → enter → run detail (expanded
        # scroll) → esc back; then d → drivers (expanded) → esc back.
        s = Session("subviews")
        s.pump(1.2)
        s.send("H", settle=1.2)  # push runs history
        s.snap("01-runs-panels")
        s.send("\r", settle=0.8)  # open run detail (derived or stored)
        s.snap("02-run-detail-expanded")
        s.send("\x1b", settle=0.6)  # back to runs
        s.send("\x1b", settle=0.6)  # back to task list
        s.send("d", settle=1.5)  # drivers diagnostics → expanded
        s.snap("03-drivers-expanded")
        s.send("\x1b", settle=0.6)
        s.quit()

    elif sc == "overlay":
        # 'n' create → name prompt overlay; type a draft; Esc cancels
        # the whole wizard — nothing is submitted.
        s = Session("overlay")
        s.pump(1.2)
        s.send("n", settle=0.4)
        s.snap("01-name-prompt")
        s.send("scratch task", settle=0.2)
        s.snap("02-prompt-draft")
        s.send("\x1b", settle=0.3)  # cancel — nothing submitted
        s.snap("03-after-cancel")
        s.quit()

    elif sc == "narrow":
        # tui-surfaces/v1 §6: below the breakpoint the context panel
        # collapses to an on-demand sheet; widening restores docking.
        s = Session("narrow")
        s.set_size(70, 32)
        s.pump(1.2)
        s.snap("01-narrow-no-sheet")
        s.send("\t")  # Tab → open context sheet
        s.pump(0.3)
        s.snap("02-narrow-sheet")
        s.send("\x1b", settle=0.2)  # Esc → close sheet
        s.snap("03-narrow-sheet-closed")
        s.set_size(120, 32)  # widen → docked context returns
        s.pump(0.5)
        s.snap("04-wide-docked-again")
        s.quit()

    elif sc == "mouse":
        # tui-surfaces/v1 §5: SGR mouse — click selects, wheel scrolls,
        # click on context panel focuses it.
        s = Session("mouse")
        s.pump(1.2)
        s.snap("01-before-click")
        # Click the 2nd task row (SGR coords are 1-based; screen row
        # 3 inside the primary panel lands on "nightly digest").
        s.send("\x1b[<0;10;3M\x1b[<0;10;3m", settle=0.3)
        s.snap("02-after-click-row2")
        # Wheel down → selection moves down.
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.snap("03-after-wheel")
        # Click inside the docked context panel (right side, x≈110).
        s.send("\x1b[<0;110;8M\x1b[<0;110;8m", settle=0.3)
        s.snap("04-context-focused")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
