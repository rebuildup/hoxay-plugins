#!/usr/bin/env python3
import html, os, re, subprocess
from pathlib import Path

import sys

CHROME = os.environ.get(
    "CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
)
TMP = Path("/tmp/sessions-readme-render")
TMP.mkdir(parents=True, exist_ok=True)
SRC = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("shots")
OUT = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("img")
OUT.mkdir(parents=True, exist_ok=True)

GROUPS = {
    "cli-01-dispatch": ["01-dispatch.txt"],
    "cli-02-continue": ["02-bind.txt", "02-observe.txt", "02-plan.txt"],
    "cli-03-transfer-plan": ["03-handoff-ref.txt", "03-plan.txt"],
    "cli-04-transfer-bind": ["03-transfer-observe.txt", "03-bind.txt"],
    "cli-05-settle": ["04-fork.txt", "04-close.txt", "04-list.txt"],
    "cli-06-fail-closed": ["04-closed-guard.txt", "04-stale.txt"],
    "cli-07-history": ["04-history.txt"],
}

FONT = 22
CHAR_W = 13.2
LINE_H = 35.0
PAD_X = 44
PAD_Y = 36
MAX_W = 1400

CSS = f"""
* {{ margin:0; padding:0; box-sizing:border-box; }}
body {{ background:#0d1117; padding:{PAD_Y//2}px {PAD_X//2 - 10}px;
  font:{FONT}px/{LINE_H}px "SF Mono", Menlo, Consolas, monospace; }}
.cmd {{ color:#7ee787; white-space:pre-wrap; word-break:break-all; }}
.cmd::before {{ content:"$ "; color:#8b949e; }}
pre.out {{ white-space:pre-wrap; word-break:break-all; color:#c9d1d9; }}
.blank {{ height:10px; }}
.j-key {{ color:#79c0ff; }} .j-str {{ color:#a5d6ff; }} .j-num {{ color:#f2cc60; }}
.j-bool {{ color:#ff9bce; }} .j-null {{ color:#8b949e; }}
"""

def highlight_json(line: str) -> str:
    esc = html.escape(line, quote=False)
    esc = re.sub(r'"((?:[^"\\]|\\.)*)"(\s*:)?',
                 lambda m: f'<span class="j-str">"{m.group(1)}"</span>' + (f'<span class="j-key">{m.group(2)}</span>' if m.group(2) else ''), esc)
    esc = re.sub(r'\b(true|false)\b', r'<span class="j-bool">\1</span>', esc)
    esc = re.sub(r'\bnull\b', r'<span class="j-null">null</span>', esc)
    esc = re.sub(r'(?<![\w".])-?\d+(?:\.\d+)?(?![\w"])', r'<span class="j-num">\0</span>', esc)
    return esc

def lines_of(files):
    out = []
    for f in files:
        out += (SRC / f).read_text().splitlines()
    return out

def render_body(name):
    parts = []
    for f in GROUPS[name]:
        for raw in (SRC / f).read_text().splitlines():
            if raw.startswith("$ "):
                parts.append(f'<div class="cmd">{html.escape(raw[2:])}</div>')
            elif raw.strip() == "":
                parts.append('<div class="blank"></div>')
            else:
                inner = highlight_json(raw) if raw.lstrip()[:1] in '{["-0123456789tfn' else html.escape(raw)
                parts.append(f'<pre class="out">{inner}</pre>')
    return "".join(parts)

def measure(files, width):
    usable = width - PAD_X
    h = PAD_Y
    for f in files:
        for raw in (SRC / f).read_text().splitlines():
            if raw.strip() == "":
                h += 10; continue
            n = len(raw) + (2 if raw.startswith("$ ") else 0)
            wraps = max(1, (n * CHAR_W + usable - 1) // usable)
            h += wraps * LINE_H
    return int(h) + 48

def main():
    for name, files in GROUPS.items():
        maxlen = max(len(l) for l in lines_of(files)) + 2
        width = min(MAX_W, int(maxlen * CHAR_W) + PAD_X + 16)
        height = measure(files, width)
        body = render_body(name)
        doc = f'<!doctype html><html><head><meta charset="utf-8"><style>{CSS}</style></head><body>{body}</body></html>'
        h = TMP / f"{name}.html"; h.write_text(doc)
        png = OUT / f"{name}.png"
        subprocess.run([CHROME, "--headless=new", "--disable-gpu",
                        f"--screenshot={png}", f"--window-size={width},{height}",
                        "--hide-scrollbars", f"file://{h}"], check=True, capture_output=True)
        print(f"{png.name} {width}x{height} maxlen={maxlen}")

main()
