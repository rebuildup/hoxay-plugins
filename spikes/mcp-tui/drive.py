#!/usr/bin/env python3
"""PTY driver for the rebuildup.mcp diagnostics TUI (tui-visual-v1 evidence).

Spawns `plugins/mcp/bin/mcp tui` under a real PTY, sends keystrokes and
mouse events, and snapshots the screen via pyte at each step. Produces
evidence/*.txt screen snapshots plus a raw ANSI typescript per scenario.

The mcp diagnostics surface reads the plugin's own in-process
capability document — no herdr socket or fixture seeding is required.
The child env is still scrubbed of every ambient HERDR_* variable for
hygiene; MCP_TUI_SOCKET may pin HERDR_SOCKET_PATH.

Usage:
  MCP_TUI_BIN=/path/to/mcp /tmp/pyte-venv/bin/python spikes/mcp-tui/drive.py [scenario]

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
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
BIN = os.environ.get("MCP_TUI_BIN", os.path.join(REPO, "plugins", "mcp", "bin", "mcp"))
EV = os.path.join(HERE, "..", "..", "docs", "verification", "mcp-tui")
COLS, ROWS = 110, 32


def child_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
    socket_path = os.environ.get("MCP_TUI_SOCKET")
    if socket_path:
        env["HERDR_SOCKET_PATH"] = socket_path
    env["TERM"] = "xterm-256color"
    # Evidence captures simulate a color-capable terminal; drop ambient
    # NO_COLOR (the binary honors it correctly at runtime).
    env.pop("NO_COLOR", None)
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
        self.frames = {}
        self.typefile = open(os.path.join(EV, f"{name}.typescript"), "wb")

    def set_size(self, cols, rows):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        # Recreate the pyte screen/stream so snapshots match the new
        # geometry (raw typescript keeps accumulating).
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

    def find_text(self, needle, row=None):
        """(x, y) of the first cell whose row text contains `needle`.
        `row` restricts the search to one screen row."""
        rows = [row] if row is not None else range(self.screen.lines)
        for y in rows:
            text = "".join(
                self.screen.buffer[y][x].data or " " for x in range(self.screen.columns)
            )
            idx = text.find(needle)
            if idx >= 0:
                return idx, y
        return None

    def find_text_last(self, needle):
        """(x, y) of the LAST row containing `needle` (bottom-up)."""
        for y in range(self.screen.lines - 1, -1, -1):
            pos = self.find_text(needle, row=y)
            if pos:
                return pos
        return None

    def click_text(self, needle, row=None, settle=0.3):
        """Left-click the center of the first `needle` occurrence."""
        pos = self.find_text(needle, row)
        if pos is None:
            raise RuntimeError(f"click_text: {needle!r} not found")
        x, y = pos
        # SGR mouse coords are 1-based; pyte buffer cells are 0-based.
        self.mouse(0, x + max(1, len(needle) // 2) + 1, y + 1, settle=settle)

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
        if self.proc.poll() is None:
            try:
                self.send("q", settle)
            except OSError:
                pass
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
        # tui-visual-v1 §5: console (header `button()` chips, muted
        # summary row, themed item rows, hint footer) + chromeless
        # scroll canvases for detail/overview/reference/raw + a
        # shared-chrome help dialog.
        s = Session("main")
        s.pump(1.0)
        s.snap("01_console")
        s.send("j")
        s.snap("02_selected")
        # Enter → detail canvas.
        s.send("\r")
        s.pump(0.3)
        s.snap("03_detail_canvas")
        # Tool detail fits the viewport — j is an honest no-op here;
        # real scroll travel is exercised on the raw JSON canvas and
        # in the mouse scenario.
        s.send("j", settle=0.15)
        s.send("j", settle=0.15)
        s.snap("04_detail_scroll")
        s.send("\x1b", settle=0.2)  # Esc: canvas back to console
        # '/' filter: narrow to tools only, then clear.
        s.send("/")
        s.send("herdr", settle=0.1)
        s.snap("05_filter_draft")
        s.send("\r", settle=0.3)
        s.snap("06_filtered")
        s.send("/", settle=0.1)
        for _ in range(5):
            s.send("\x7f", settle=0.02)
        s.send("\r", settle=0.3)
        s.snap("07_filter_cleared")
        # Kind cycle: all → tools → plugins → all.
        s.send("f", settle=0.3)
        s.snap("08_kind_tools")
        s.send("f", settle=0.3)
        s.snap("09_kind_plugins")
        s.send("f", settle=0.3)  # plugins → all
        # Document canvases.
        s.send("o", settle=0.3)
        s.snap("10_overview_canvas")
        s.send("\x1b", settle=0.2)
        s.send("i", settle=0.3)
        s.snap("11_reference_canvas")
        s.send("\x1b", settle=0.2)
        s.send("v", settle=0.3)
        s.snap("12_raw_canvas")
        for _ in range(5):
            s.send("j", settle=0.1)
        s.snap("12b_raw_scrolled")
        s.send("\x1b", settle=0.2)
        # Help dialog.
        s.send("?", settle=0.3)
        s.snap("13_help_dialog")
        s.send("\x1b", settle=0.2)
        # Capability reload via key.
        s.send("r", settle=0.5)
        s.snap("14_reloaded")
        s.quit()

    elif sc == "narrow":
        # tui-visual-v1 §5.8: header chips degrade by width tier
        # (right-to-left drop, refresh last); rows ellipsize; the
        # console stays fully keyboard-navigable at every width.
        s = Session("narrow", cols=120, rows=24)
        s.pump(1.0)
        s.snap("01_w120")
        for w in (80, 60, 40):
            s.set_size(w, 18)
            s.pump(0.5)
            s.snap(f"02-w{w}")
        # Keyboard navigation still works at the narrowest width.
        s.send("j", settle=0.2)
        s.snap("03_w40_selected")
        s.send("\r", settle=0.4)
        s.pump(0.4)
        s.snap("04_w40_detail")
        s.send("\x1b", settle=0.2)
        s.set_size(COLS, ROWS)
        s.pump(0.5)
        s.snap("05_wide_again")
        s.quit()

    elif sc == "mouse":
        # tui-visual-v1 §5: chip clicks open canvases, row clicks move
        # the cursor, wheel nudges the console selection or scrolls a
        # pushed view.
        s = Session("mouse")
        s.pump(1.0)
        s.snap("01_before_click")
        # ' overview ' chip (header row) → overview canvas.
        s.click_text(" overview ", row=0)
        s.pump(0.4)
        s.snap("02_chip_overview")
        s.send("\x1b", settle=0.2)
        # Row click selects the item (does not open detail).
        s.click_text("session_snapshot")
        s.snap("03_row_click_selected")
        # Enter opens the detail canvas; shrink the viewport so the
        # wheel has real scroll travel, then scroll down/up.
        s.send("\r", settle=0.4)
        s.pump(0.4)
        s.set_size(COLS, 14)
        s.pump(0.4)
        s.snap("04_detail")
        s.mouse(65, 40, 5)
        s.snap("05_detail_scrolled")
        s.mouse(64, 40, 5)
        s.snap("06_detail_scrolled_up")
        s.send("\x1b", settle=0.2)
        s.set_size(COLS, ROWS)
        s.pump(0.5)
        # Wheel over the console list nudges the selection.
        s.mouse(65, 20, 12)
        s.snap("07_wheel_nudge")
        # ' refresh ' chip → honest capability reload (in-process).
        s.click_text(" refresh ", row=0)
        s.pump(1.0)
        s.snap("08_after_refresh")
        s.quit()

    else:
        sys.exit(f"unknown scenario: {sc}")


if __name__ == "__main__":
    main()
