#!/usr/bin/env python3
"""PTY driver for the rebuildup.projects SCRIPTS panel-centric TUI
(Issue #413 evidence).

Spawns `projects tui-scripts main` under a real PTY against the same
scratch registry/config as docs/verification/projects-tui/drive.py (state: 3 projects;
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
    "PROJECTS_TUI_BIN", os.path.join(REPO_ROOT, "target", "release", "projects")
)
STATE = os.environ.get("PROJECTS_TUI_STATE", "/tmp/projects-tui-state")
CONFIG = os.environ.get("PROJECTS_TUI_CONFIG", "/tmp/projects-tui-config")
EV = os.path.join(HERE, "..", "..", "docs", "verification", "projects-scripts-tui")
COLS, ROWS = 120, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    env["TERM"] = "xterm-256color"
    env["HERDR_PLUGIN_STATE_DIR"] = STATE
    env["HERDR_PLUGIN_CONFIG_DIR"] = CONFIG
    # Pin the socket to the isolated tui542 session; reads stay on
    # isolated data, never the live session.
    env["HERDR_SOCKET_PATH"] = os.environ.get(
        "PROJECTS_TUI_HERDR_SOCKET",
        "/tmp/herdr-iso-tui542/xdg-config/herdr/sessions/tui542/herdr.sock",
    )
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

    def find_text(self, needle, row=None):
        """(x, y) of the first cell whose row text contains `needle`."""
        rows = [row] if row is not None else range(self.screen.lines)
        for y in rows:
            text = "".join(
                self.screen.buffer[y][x].data or " " for x in range(self.screen.columns)
            )
            idx = text.find(needle)
            if idx >= 0:
                return idx, y
        return None

    def click_text(self, needle, row=None, settle=0.3):
        """Left-click the center of the first `needle` occurrence."""
        pos = self.find_text(needle, row)
        if pos is None:
            raise RuntimeError(f"click_text: {needle!r} not found")
        x, y = pos
        # SGR mouse coords are 1-based; pyte buffer cells are 0-based.
        self.mouse(x + max(1, len(needle) // 2) + 1, y + 1)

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
        self.frames[label] = len(self.raw)
        with open(os.path.join(EV, f"{self.name}.frames.json"), "w") as f:
            json.dump(self.frames, f, indent=1)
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
        s = Session("main")
        s.pump(2.5)  # `list --all` loads on a worker thread
        s.snap("01_target_console")
        s.send("j")
        s.snap("02_selection_moved")
        s.send("k", settle=0.3)  # back to hoxay (first target)
        # Enter on hoxay → repo-pick dialog (project has 2 repos).
        s.send("\r", settle=1.2)
        s.snap("03_repo_pick_overlay")
        # Enter picks the first repo (hoxay-plugins, has t3.json).
        s.send("\r", settle=1.2)
        s.snap("04_script_list_console")
        s.send("j")
        s.snap("05_script_selection")
        # Enter → expanded script detail (Paged canvas).
        s.send("\r", settle=0.8)
        s.snap("06_script_detail_expanded")
        s.send("\x1b", settle=0.5)  # Esc → back to script list
        # x → run confirm dialog (never accepted).
        s.send("x", settle=0.5)
        s.snap("07_run_confirm_overlay")
        s.send("\x1b", settle=0.4)
        # R → runs view for this target.
        s.send("R", settle=1.2)
        s.snap("08_runs_console")
        s.send("\r", settle=1.0)  # open first run → expanded detail
        s.snap("09_run_detail_expanded")
        s.send("l", settle=1.2)  # logs → expanded paged view
        s.snap("10_run_logs_expanded")
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.send("\x1b", settle=0.4)
        s.quit()

    elif sc == "allruns":
        # Target picker → 'all runs' → runs across projects.
        s = Session("allruns")
        s.pump(2.5)
        s.click_text("all runs", settle=0.4)
        s.snap("01_allruns_selected")
        s.send("\r", settle=1.2)
        s.snap("02_runs_console")
        s.send("j")
        s.snap("03_run_selection")
        s.quit()

    elif sc == "overlay":
        # Repo-path prompt dialog over the suspended console.
        s = Session("overlay")
        s.pump(2.5)
        s.click_text("repo path", settle=0.4)
        s.send("\r", settle=0.5)
        s.snap("01_repopath_prompt")
        s.send("/tmp/repos/typed", settle=0.2)
        s.snap("02_prompt_draft")
        s.send("\x1b", settle=0.3)  # cancel — nothing submitted
        s.snap("03_after_cancel")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8 width matrix: 120/80/60/40 — the console
        # stays single-column; chips clip honestly.
        s = Session("narrow")
        s.pump(2.5)
        s.snap("01_wide_console")
        s.set_size(80, 32)
        s.pump(0.4)
        s.snap("02_w80_console")
        s.set_size(60, 32)
        s.pump(0.4)
        s.snap("03_w60_console")
        s.set_size(40, 32)
        s.pump(0.4)
        s.snap("04_w40_console")
        # hoxay has 2 repos → repo-pick dialog, then Enter picks the
        # first (hoxay-plugins) → script list at w40.
        s.send("\r", settle=0.8)
        s.snap("05_w40_repo_pick")
        s.send("\r", settle=1.2)
        s.snap("06_w40_script_list")
        s.send("\x1b", settle=0.4)  # back to target console
        s.set_size(120, 32)
        s.pump(0.4)
        s.snap("07_wide_console")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v1 §5 + tui-surfaces/v2 §5: clicks hit rows/chips
        # by text, wheel scrolls the expanded canvas.
        s = Session("mouse")
        s.pump(2.5)
        s.snap("01_target_console")
        # Click the hoxay item row ("hoxay · 2 repos" metadata needle —
        # unique to the row; the scope strip's "hoxay — hoxay-plugins"
        # summary would match a title needle first).
        s.click_text("hoxay · 2 repos", settle=0.4)
        s.snap("02_after_row_click")
        # Wheel down then up over the list — cursor moves +3/-3 (wraps)
        # and lands back on hoxay before Enter.
        pos = s.find_text("repo path")
        s.wheel((pos[0] if pos else 10) + 2, (pos[1] if pos else 8) + 1, down=True)
        s.snap("03_after_wheel_down")
        s.wheel((pos[0] if pos else 10) + 2, (pos[1] if pos else 8) + 1, down=False)
        # +3/-3 is symmetric, so the cursor is back on hoxay.
        # Enter → repo-pick dialog (2 repos) → Enter picks hoxay-plugins.
        s.send("\r", settle=0.8)
        s.snap("04_repo_pick")
        s.send("\r", settle=1.2)
        s.snap("05_script_list")
        s.send("j", settle=0.3)
        s.send("\r", settle=0.8)
        s.pump(0.6)
        s.snap("06_script_detail")
        # Esc → script list → R runs → Enter first run → RunDetail.
        s.send("\x1b", settle=0.4)
        s.send("R", settle=1.2)
        s.send("\r", settle=1.0)
        s.pump(0.8)
        # Shrink the viewport so the run detail wraps and scrolls.
        s.set_size(100, 14)
        s.pump(0.4)
        s.snap("07_run_detail")
        pos = s.find_text("run_id")
        s.wheel((pos[0] if pos else 10) + 2, 10)
        s.wheel((pos[0] if pos else 10) + 2, 10)
        s.snap("08_detail_scrolled")
        s.set_size(120, 32)
        s.pump(0.4)
        # Click the ` logs ` chip — same action as the `l` key.
        # (click_text's settle is ignored — mouse() pumps a fixed 0.3s;
        # the async `scripts logs` task needs an explicit pump.)
        s.click_text(" logs ")
        s.pump(1.5)
        s.snap("09_logs_via_chip")
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.send("\x1b", settle=0.3)
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
