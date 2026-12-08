#!/bin/bash
# Regenerate docs/readme-assets/tui-visual-v2/ansi/<surface>.png from the
# recorded PTY evidence, each bound to the FIRST named stable frame of
# the `main` scenario (the canonical console state) via render-ansi.py
# --frame. Dimensions and the frame label are read from the evidence
# itself (frames.json + the snap .txt header), never hardcoded.
#
# Requires: python3 with pyte (render-ansi.py), headless Chrome.
# Usage: ./render-ansi-index.sh [surface ...]
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
OUT=$HERE/tui-visual-v2/ansi
PY="${CAP_PY:-python3}"
ONLY="${@:-}"
want() { [ -z "$ONLY" ] || [[ " $ONLY " == *" $1 "* ]]; }

for d in "$REPO"/spikes/*-tui; do
  name="$(basename "$d" -tui)"
  want "$name" || continue
  ts=$d/evidence/main.typescript
  frames=$d/evidence/main.frames.json
  if [ ! -f "$ts" ] || [ ! -f "$frames" ]; then
    echo "SKIP $name (no main.typescript/frames.json — run drive.py main first)"
    continue
  fi
  read -r label dims <<<"$("$PY" - "$frames" "$d/evidence" <<'PYEOF'
import json, re, sys
from pathlib import Path
frames = json.loads(Path(sys.argv[1]).read_text())
label = next(iter(frames))  # first recorded snap = canonical console
ev = Path(sys.argv[2])
txt = ev / f"main-{label}.txt"
m = re.search(r"size=(\d+)x(\d+)", txt.read_text().splitlines()[0])
print(label, f"{m.group(1)}x{m.group(2)}" if m else "")
PYEOF
)"
  if [ -z "$dims" ]; then
    echo "SKIP $name (no size in $label snapshot header)"
    continue
  fi
  mkdir -p "$OUT"
  "$PY" "$HERE/render-ansi.py" "$ts" "$OUT/$name.png" "$dims" \
    --frame "$label" "$name — main console"
done
