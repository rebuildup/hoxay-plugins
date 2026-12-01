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
        s.set_size(120, 30)
        s.pump(1.5)  # checkpoint list loads on a worker thread
        s.snap("01-console")
        s.send("j")
        s.pump(0.3)
        s.snap("02-selection-moved")
        # Enter → expanded checkpoint detail overlay over the console.
        s.send("\r", settle=1.2)
        s.snap("03-detail-overlay")
        s.send("\x1b", settle=0.5)  # Esc → back to console
        s.snap("04-back-to-console")
        # 'f' focuses the repo field; type + Enter commits + reloads.
        s.send("f", settle=0.3)
        s.snap("05-repo-field-focus")
        s.send("/tmp/ck-repo", settle=0.2)
        s.send("\r", settle=1.2)
        s.snap("06-repo-filter-applied")
        # 'l' opens the limit menu.
        s.send("l", settle=0.5)
        s.snap("07-limit-menu")
        s.send("\x1b", settle=0.3)
        # 'g' → groups expanded overlay.
        s.send("g", settle=1.2)
        s.snap("08-groups-overlay")
        s.send("\r", settle=1.2)  # open group detail
        s.snap("09-group-detail-overlay")
        s.send("\x1b", settle=0.5)
        s.send("\x1b", settle=0.5)
        s.quit()

    elif sc == "menus":
        # 'C' capture-target menu, 'm' maintenance menu — both are
        # Select overlays over the console.
        s = Session("menus")
        s.pump(1.5)
        s.send("C", settle=0.5)
        s.snap("01-capture-menu")
        s.send("\x1b", settle=0.3)
        s.send("m", settle=0.5)
        s.snap("02-maintenance-menu")
        s.send("\x1b", settle=0.3)
        s.send("G", settle=1.5)  # gc dry-run → retention overlay
        s.snap("03-retention-overlay")
        s.send("\x1b", settle=0.5)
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
        # v2 narrow modes: secondary chips/fields hide by width while
        # keys stay live; no clipped controls.
        s = Session("narrow")
        s.set_size(70, 30)
        s.pump(1.5)
        s.snap("01-w70-console")
        s.set_size(48, 24)
        s.pump(0.6)
        s.snap("02-w48-console")
        s.set_size(40, 20)
        s.pump(0.6)
        s.snap("03-w40-console")
        s.set_size(120, 30)
        s.pump(0.6)
        s.snap("04-wide-again")
        s.quit()

    elif sc == "mouse":
        # v2 §5: click row selects, wheel scrolls, chip clicks open
        # menus, field click focuses, confirm buttons are clickable.
        s = Session("mouse")
        s.pump(1.5)
        s.snap("01-console")
        # Click the 2nd checkpoint row (row index 1 → screen row 5:
        # header=1, controls=2, list filter/rows start ~row 4-5).
        s.send("\x1b[<0;10;6M\x1b[<0;10;6m", settle=0.4)
        s.snap("02-after-row-click")
        # Wheel down moves the selection.
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.send("\x1b[<65;10;8M", settle=0.2)
        s.snap("03-after-wheel")
        # Click the repo field (controls row = screen row 1 → SGR 2).
        s.send("\x1b[<0;8;2M\x1b[<0;8;2m", settle=0.3)
        s.snap("04-field-focused")
        s.send("x", settle=0.2)   # types into the focused field
        s.send("\x1b", settle=0.2)  # Esc blurs the field (text kept)
        # Click the limit chip on the controls row (~col 36).
        s.send("\x1b[<0;36;2M\x1b[<0;36;2m", settle=0.4)
        s.snap("05-limit-menu-click")
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
