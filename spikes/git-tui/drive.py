#!/usr/bin/env python3
"""PTY driver for the rebuildup.git panel-centric TUI (Issue #397 evidence).

Spawns `git tui --cwd <repo>` under a real PTY, sends keystrokes, and
snapshots the screen via pyte at each step. Produces evidence/*.txt
screen snapshots plus a raw ANSI typescript per scenario.

The git main surface pins a repo via --cwd; no herdr socket or pane is
required for the read paths exercised here. The child env is still
scrubbed of every ambient HERDR_* variable for hygiene.

Usage:
  GIT_TUI_REPO=/path/to/repo /tmp/pyte-venv/bin/python spikes/git-tui/drive.py [scenario]

  GIT_TUI_BIN overrides the binary (default: a locally built
  target/release/git; plugins/git/bin/git is the freshness-gated
  launcher and also works).

Requires pyte (`python3 -m venv /tmp/pyte-venv && /tmp/pyte-venv/bin/pip
install pyte`).
"""
import fcntl
import json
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
    "GIT_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "git")
)
REPO = os.environ.get("GIT_TUI_REPO", "/tmp/git-tui-repo")
EV = os.path.join(HERE, "..", "..", "docs", "verification", "git-tui")
COLS, ROWS = 110, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    # Evidence captures simulate a color-capable terminal; drop ambient
    # NO_COLOR (the binary honors it correctly at runtime).
    env.pop("NO_COLOR", None)
    return env


class Session:
    def __init__(self, name):
        self.name = name
        self.master, slave = pty.openpty()
        self.set_size(COLS, ROWS)
        self.proc = subprocess.Popen(
            [BIN, "tui", "--cwd", REPO],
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
        self.frames = {}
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
        self.frames[label] = len(self.raw)
        with open(os.path.join(EV, f"{self.name}.frames.json"), "w") as f:
            json.dump(self.frames, f, indent=1)
        print(f"--- {self.name}/{label} (bg_rows={marked}) ---")
        for line in lines:
            print(line)

    def quit(self, settle=0.4):
        # `q` steps back (sheet → unfocus → pop) before quitting, so
        # send it a few times until the process exits.
        for _ in range(4):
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
            self.proc.wait()
        self.typefile.close()
        rc = self.proc.returncode
        print(f"exit status: {rc}")
        if rc != 0:
            raise RuntimeError(f"{self.name}: unexpected exit status {rc}")


def main():
    os.makedirs(EV, exist_ok=True)
    sc = sys.argv[1] if len(sys.argv) > 1 else "main"

    if sc == "main":
        # v2 operations console: state strip + section tabs + direct
        # elements (chips, fields, menus, overlays).
        s = Session("main")
        s.pump(3.0)
        s.snap("01_changes")
        s.send("2", settle=0.5)
        s.snap("02_commit_section")
        s.send("3", settle=0.7)
        s.snap("03_history")
        s.send("\r", settle=0.9)  # open commit pager
        s.snap("04_commit_pager")
        s.send("\x1b", settle=0.4)
        s.send("4", settle=0.5)
        s.snap("05_compare")
        s.send("5", settle=0.7)
        s.snap("06_sync")
        s.send("1", settle=0.4)
        s.send("?", settle=0.3)
        s.snap("07_help")
        s.send("\x1b", settle=0.2)
        # tier-2 actions menu (tui-visual-v2 §2.8): grouped entries with
        # disabled reasons; esc closes.
        s.send("a", settle=0.4)
        s.snap("08_actions_menu")
        s.send("\x1b", settle=0.2)
        s.quit()

    elif sc == "mutations":
        # Confirm-gated mutations end to end: stage all -> commit.
        s = Session("mutations")
        s.pump(3.0)
        s.send("S", settle=0.5)   # stage all -> confirm overlay
        s.snap("01_stage_confirm")
        s.send("y", settle=0.9)
        s.snap("02_staged")
        s.send("2", settle=0.4)
        s.send("i", settle=0.2)
        s.send("wip", settle=0.2)
        s.send("\x1b", settle=0.2)
        s.send("c", settle=0.5)   # commit -> confirm overlay
        s.snap("03_commit_confirm")
        s.send("y", settle=2.0)
        s.snap("04_committed")
        s.quit()

    elif sc == "fields":
        # Inline field editing: compare base + history filter.
        s = Session("fields")
        s.pump(3.0)
        s.send("4", settle=0.5)
        s.send("b", settle=0.2)   # focus base field
        s.send("HEAD~0", settle=0.2)
        s.send("\x1b", settle=0.2)
        s.send("c", settle=1.2)   # run compare -> pager
        s.snap("01_compare_pager")
        s.send("b", settle=0.4)   # rebase prompt inside pager
        s.snap("02_rebase_prompt")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("3", settle=0.5)
        s.send("/", settle=0.2)
        s.send("initial", settle=0.3)
        s.send("\x1b", settle=0.2)
        s.snap("03_history_filtered")
        s.quit()

    elif sc == "mouse":
        # SGR mouse: tab click, row click, chip click, overlay buttons.
        s = Session("mouse")
        s.pump(3.0)
        # v2 band layout: row 1 context, row 2 scope tabs, body from
        # row 3. Tab hit rects are 0-based x; SGR coords are 1-based.
        s.send("\x1b[<0;20;2M\x1b[<0;20;2m", settle=0.5)  # history tab
        s.snap("01_tab_click")
        s.send("\x1b[<0;10;4M\x1b[<0;10;4m", settle=0.9)  # commit row -> pager
        s.snap("02_row_click_pager")
        s.send("\x1b", settle=0.4)
        s.send("\x1b[<0;3;2M\x1b[<0;3;2m", settle=0.4)   # changes tab
        # click the right-aligned `diff` affordance on the unstaged
        # file row (prefer src/main.rs so the pager shows a real diff).
        target = None
        for i, ln in enumerate(s.screen.display):
            if ln.rstrip().endswith("diff") and "diff —" not in ln:
                if "src/main.rs" in ln:
                    target = (i, ln)
                    break
                if target is None:
                    target = (i, ln)
        if target is not None:
            i, ln = target
            col = len(ln.rstrip()) - 2  # SGR is 1-based; aim inside
            s.send(f"\x1b[<0;{col};{i+1}M\x1b[<0;{col};{i+1}m", settle=0.9)
        s.snap("03_file_diff_click")
        s.send("\x1b", settle=0.4)
        s.send("S", settle=0.4)   # keyboard stage-all -> confirm
        s.snap("04_confirm")
        # click the confirm button: locate the footer line carrying
        # `cancel`/`confirm` and aim inside the confirm word.
        for i, ln in enumerate(s.screen.display):
            j = ln.rfind("confirm")
            if j > 0 and "cancel" in ln:
                col = j + 2  # SGR is 1-based; aim inside the word
                s.send(f"\x1b[<0;{col};{i+1}M\x1b[<0;{col};{i+1}m", settle=0.9)
                break
        s.snap("05_after_confirm_click")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §6 width modes: 40/60/80 split + 92/120 wide.
        s = Session("narrow")
        s.set_size(40, 24)
        s.pump(3.0)
        s.snap("01_w40")
        s.set_size(60, 26)
        s.pump(0.5)
        s.snap("02_w60")
        s.set_size(80, 28)
        s.pump(0.5)
        s.snap("03_w80")
        s.set_size(92, 30)
        s.pump(0.5)
        s.snap("04_w92")
        s.set_size(120, 32)
        s.pump(0.5)
        s.snap("05_w120")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
