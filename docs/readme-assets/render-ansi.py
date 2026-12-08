#!/usr/bin/env python3
"""Render a recorded PTY typescript (raw ANSI) to a style-preserving PNG.

Unlike render-tui.py (which flattens evidence .txt dumps to plain
text), this replays the ANSI stream through pyte and emits per-cell
foreground/background colors, so theme palette and selection surfaces
are visible — the "actual ANSI style preserving render" required by
the tui-visual-v2 evidence index.

The render is bound to a NAMED STABLE FRAME: drive.py records the
byte offset of every snap() into <scenario>.frames.json, and --frame
selects one. Only the stream up to that offset is replayed, so output
after the alternate-screen exit (shell prompt, teardown noise) can
never leak into the TUI render. The frame is rejected when the
frames index is missing, the label is unknown, or the stream was not
inside the alternate screen at that offset.

Usage: python3 docs/readme-assets/render-ansi.py <in.typescript> <out.png> <cols>x<rows> --frame <label> [title]
"""
import html
import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pyte

CHROME = os.environ.get(
    "CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
)
TMP = Path("/tmp/tui-readme-render")
TMP.mkdir(parents=True, exist_ok=True)

FONT = 20
CHAR_W = 12.0
LINE_H = 30.0
PAD_X = 40
PAD_Y = 32
MAX_W = 1400

CSS = f"""
* {{ margin:0; padding:0; box-sizing:border-box; }}
body {{ background:#0d1117; padding:{PAD_Y//2}px {PAD_X//2 - 8}px;
  font:{FONT}px/{LINE_H}px "SF Mono", Menlo, Consolas, monospace; }}
pre {{ white-space:pre;
  /* pyte reports terminal-default fg as "default" and emits no color;
     without this the browser's black default lands on the dark canvas
     (#549 R3-03 — in/out/cache labels rendered black-on-black). The
     ANSI index renders dark-theme typescripts, so default fg is the
     light terminal default. */
  color:#d7dce2; }}
.blank {{ height:{LINE_H * 0.55:.0f}px; }}
h1 {{ font:{int(FONT * 0.72)}px/1.4 "SF Mono", Menlo, monospace;
  color:#8b949e; margin-bottom:{LINE_H * 0.4:.0f}px; letter-spacing:0.06em; }}
"""


# Alternate-screen enter/exit sequences we treat as lifecycle markers.
# Covers the modes TUIs actually use: 1049 (cursor+alt buffer), 1047/1048
# (alt buffer / save cursor), and the legacy 47.
_ALT_RE = re.compile(rb"\x1b\[\?(4[78]|104[789])(h|l)")


def alt_screen_active(data: bytes) -> bool:
    """True when the stream's LAST alt-screen mode change is an enter."""
    last = None
    for m in _ALT_RE.finditer(data):
        last = m
    if last is None:
        return False
    return last.group(2) == b"h"


def load_typescript(path, cols, rows, frame):
    src = Path(path)
    data = src.read_bytes()
    if frame is not None:
        meta_path = src.with_suffix(".frames.json")
        if not meta_path.exists():
            sys.exit(f"missing frame index: {meta_path}")
        meta = json.loads(meta_path.read_text())
        if frame not in meta:
            sys.exit(f"frame {frame!r} not in {meta_path} (have: {sorted(meta)})")
        data = data[: meta[frame]]
        if not alt_screen_active(data):
            sys.exit(
                f"frame {frame!r} is not inside the alternate screen "
                f"(alt-screen exit precedes the frame offset)"
            )
    screen = pyte.Screen(cols, rows)
    stream = pyte.Stream(screen)
    stream.feed(data.decode("utf-8", errors="replace"))
    return screen


def style_of(char):
    fg = char.fg if char.fg != "default" else None
    bg = char.bg if char.bg != "default" else None
    parts = []
    if fg:
        parts.append(f"color:#{fg}")
    if bg:
        parts.append(f"background:#{bg}")
    if char.bold:
        parts.append("font-weight:bold")
    if char.italics:
        parts.append("font-style:italic")
    if char.reverse:
        # pyte does not swap fg/bg for reverse; approximate by swapping.
        if fg and bg:
            parts = [f"color:#{bg}", f"background:#{fg}"]
        elif bg:
            parts = [f"color:#{bg}"]
    if char.strikethrough:
        parts.append("text-decoration:line-through")
    if char.underscore:
        parts.append("text-decoration:underline")
    return ";".join(parts)


def render_html(screen, title):
    lines = []
    for y in range(screen.lines):
        row = screen.buffer[y]
        # Group consecutive cells sharing the same style into spans.
        spans = []
        cur_style = None
        cur_text = []
        for x in range(screen.columns):
            ch = row[x]
            style = style_of(ch)
            if style != cur_style:
                if cur_text:
                    spans.append((cur_style, "".join(cur_text)))
                cur_style = style
                cur_text = []
            cur_text.append(ch.data if ch.data else " ")
        if cur_text:
            spans.append((cur_style, "".join(cur_text)))
        # Trim trailing whitespace-only tail of the row.
        text = "".join(t for _, t in spans)
        while spans and not spans[-1][1].strip():
            spans.pop()
        body = "".join(
            f'<span style="{s}">{html.escape(t)}</span>' if s else html.escape(t)
            for s, t in spans
        )
        lines.append(f"<pre>{body if body.strip() else '&nbsp;'}</pre>\n")
    maxlen = max((len(l) for l in screen.display), default=0)
    width = min(MAX_W, int(maxlen * CHAR_W) + PAD_X + 24)
    height = int(screen.lines * LINE_H + PAD_Y + (34 if title else 0)) + 30
    title_html = f"<h1>{html.escape(title)}</h1>" if title else ""
    return (
        f'<!doctype html><html><head><meta charset="utf-8">'
        f"<style>{CSS}</style></head><body>{title_html}{''.join(lines)}"
        f"</body></html>",
        width,
        height,
    )


def main():
    args = sys.argv[1:]
    frame = None
    if "--frame" in args:
        i = args.index("--frame")
        frame = args[i + 1]
        del args[i:i + 2]
    src, out = args[0], Path(args[1])
    cols, rows = (int(v) for v in args[2].split("x"))
    title = args[3] if len(args) > 3 else None
    if frame is None:
        sys.exit("--frame <label> is required (named stable frame)")
    screen = load_typescript(src, cols, rows, frame)
    doc, width, height = render_html(screen, title)
    h = TMP / (out.stem + "-ansi.html")
    h.write_text(doc)
    out.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [CHROME, "--headless=new", "--disable-gpu",
         f"--screenshot={out}", f"--window-size={width},{height}",
         "--hide-scrollbars", f"file://{h}"],
        check=True, capture_output=True)
    print(f"{out} {width}x{height}")


if __name__ == "__main__":
    main()
