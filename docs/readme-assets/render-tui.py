#!/usr/bin/env python3
"""Render spike TUI evidence dumps (pyte screen text) to README PNGs.

Usage: python3 docs/readme-assets/render-tui.py <in.txt> <out.png> [title]
Strips the `# scenario=` metadata header and trailing blank rows.
"""
import html, os, subprocess, sys
from pathlib import Path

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
pre {{ white-space:pre; color:#c9d1d9; }}
.blank {{ height:{LINE_H * 0.55:.0f}px; }}
h1 {{ font:{int(FONT * 0.72)}px/1.4 "SF Mono", Menlo, monospace;
  color:#8b949e; margin-bottom:{LINE_H * 0.4:.0f}px; letter-spacing:0.06em; }}
"""


def load(path):
    lines = []
    for raw in Path(path).read_text().splitlines():
        if raw.startswith("#"):
            continue
        lines.append(raw.rstrip())
    while lines and not lines[-1].strip():
        lines.pop()
    while lines and not lines[0].strip():
        lines.pop(0)
    return lines


def main():
    src, out = sys.argv[1], Path(sys.argv[2])
    title = sys.argv[3] if len(sys.argv) > 3 else None
    lines = load(src)
    maxlen = max((len(l) for l in lines), default=0)
    width = min(MAX_W, int(maxlen * CHAR_W) + PAD_X + 24)
    body_lines = "".join(
        f'<pre>{html.escape(l) if l.strip() else "&nbsp;"}</pre>\n' for l in lines
    )
    title_html = f"<h1>{html.escape(title)}</h1>" if title else ""
    height = int(len(lines) * LINE_H + PAD_Y + (34 if title else 0)) + 30
    doc = (
        f'<!doctype html><html><head><meta charset="utf-8">'
        f"<style>{CSS}</style></head><body>{title_html}{body_lines}</body></html>"
    )
    h = TMP / (out.stem + ".html")
    h.write_text(doc)
    out.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [CHROME, "--headless=new", "--disable-gpu",
         f"--screenshot={out}", f"--window-size={width},{height}",
         "--hide-scrollbars", f"file://{h}"],
        check=True, capture_output=True)
    print(f"{out} {width}x{height} cols={maxlen} lines={len(lines)}")


if __name__ == "__main__":
    main()
