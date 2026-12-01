#!/usr/bin/env python3
"""PTY driver for the rebuildup.checkpoints panel-centric TUI (Issue #399 evidence).

Spawns `checkpoints tui main` under a real PTY against a scratch state
dir (HERDR_PLUGIN_STATE_DIR/HERDR_PLUGIN_CONFIG_DIR pointed at
throwaway dirs pre-seeded via `checkpoints create`/`save`), sends
keystrokes, and snapshots the screen via pyte at each step. Produces
evidence/*.txt screen snapshots plus a raw ANSI typescript per
scenario.

No herdr socket is required for the read surfaces: `list` is a
state.json read; `show`/`diff` run real git against the seeded repos.
`capability` fails closed so mutations stay gated (prompts still open —
submit is never tested).

Usage:
  /tmp/pyte-venv/bin/python spikes/checkpoints-tui/drive.py [scenario]

  CKPT_TUI_BIN overrides the binary (default: a locally built
  target/release/checkpoints).
  CKPT_TUI_STATE / CKPT_TUI_CONFIG override the scratch dirs
  (defaults: /tmp/ckpt-tui-state, /tmp/ckpt-tui-config).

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
    "CKPT_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "checkpoints")
)
STATE = os.environ.get("CKPT_TUI_STATE", "/tmp/ckpt-tui-state")
CONFIG = os.environ.get("CKPT_TUI_CONFIG", "/tmp/ckpt-tui-config")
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
        s.set_size(120, 26)
        s.pump(1.2)  # checkpoint list loads on a worker thread
        s.snap("01-docked-list")
        s.send("j")
        s.snap("02-selection-moved")
        s.send("k")  # back to the first (longest-card) checkpoint
        s.pump(0.2)
        # Tab → context focus; j/k now scroll the context card.
        s.send("\t", settle=0.2)
        s.snap("03-context-focus")
        s.send("j", settle=0.2)
        s.send("j", settle=0.2)
        s.snap("04-context-scrolled")
        s.send("\t", settle=0.2)
        # Enter → expanded checkpoint detail.
        s.send("\r", settle=1.2)
        s.snap("05-expanded-detail")
        s.send("\x1b", settle=0.4)  # Esc → back to list
        s.snap("06-back-to-list")
        s.quit()

    elif sc == "subviews":
        # g → group list (panels) → enter → group detail (panels) →
        # esc back; then G → retention dry-run (expanded) → esc back.
        s = Session("subviews")
        s.pump(1.2)
        s.send("g", settle=1.2)  # push group list
        s.snap("01-group-list-panels")
        s.send("\r", settle=1.2)  # open group detail
        s.snap("02-group-detail-panels")
        s.send("\x1b", settle=0.6)  # back to group list
        s.send("\x1b", settle=0.6)  # back to checkpoint list
        s.send("G", settle=1.5)  # gc dry-run → expanded retention view
        s.snap("03-retention-expanded")
        s.send("\x1b", settle=0.6)
        s.quit()

    elif sc == "overlay":
        # 'w' create-by-repo → repo path prompt overlay; Esc cancels.
        s = Session("overlay")
        s.pump(1.2)
        s.send("w", settle=0.4)
        s.snap("01-repo-path-prompt")
        s.send("/tmp/ck-repo", settle=0.2)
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
        # Click the 3rd checkpoint row (SGR coords are 1-based;
        # inner row index 2 → screen row 3 inside the primary panel).
        s.send("\x1b[<0;10;4M\x1b[<0;10;4m", settle=0.3)
        s.snap("02-after-click-row4")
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
