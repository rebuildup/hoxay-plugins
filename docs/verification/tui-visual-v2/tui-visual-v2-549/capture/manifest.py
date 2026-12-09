#!/usr/bin/env python3
"""Evidence manifest generator (#549 R3-01).

Binds every real-pixel capture and every readme-assets index render
to scenario + frame + actual cell dimensions + fixture digest +
source/payload SHA + image digest, written as manifest.json files
next to the assets they describe.

Usage: manifest.py [REPO]   (default: git toplevel of this script)
"""
import hashlib
import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(
    subprocess.run(["git", "rev-parse", "--show-toplevel"],
                   capture_output=True, text=True, cwd=HERE).stdout.strip()
    or HERE.parents[4]
)
ANCHORS = json.loads((HERE / "anchors.json").read_text())
REALPIXELS = REPO / "docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels"
INDEX = REPO / "docs/readme-assets/tui-visual-v2"
EVIDENCE = REPO / "docs/verification"


def sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def fixture_digest(surface: str) -> dict:
    """sha256 over every fixture path listed in anchors.json."""
    out = {}
    for raw in ANCHORS.get(surface, {}).get("fixture", []):
        p = Path(raw)
        if not p.exists():
            out[raw] = "missing"
            continue
        if p.is_file():
            out[raw] = sha256_file(p)
        else:
            h = hashlib.sha256()
            for f in sorted(p.rglob("*")):
                if f.is_file():
                    h.update(str(f.relative_to(p)).encode())
                    h.update(sha256_file(f).encode())
            out[raw] = h.hexdigest()
    return out


def payload_sha(binary: Path) -> str:
    try:
        out = subprocess.run([str(binary), "capability"],
                             capture_output=True, text=True, timeout=10)
        return json.loads(out.stdout).get("build", {}).get("git_sha", "")
    except Exception:
        return ""


def payload_map() -> dict:
    """surface -> payload binary path (plugins are 1:1 with surfaces
    except git-forge/projects-scripts which share their plugin)."""
    m = {
        "git": "plugins/git/bin/git",
        "git-forge": "plugins/git/bin/git",
        "projects": "plugins/projects/bin/projects",
        "projects-scripts": "plugins/projects/bin/projects",
    }
    for s in ANCHORS:
        if s.startswith("_") or s in m:
            continue
        m[s] = f"plugins/{s}/bin/{s}"
    return m


def first_frame(surface: str) -> str:
    d = EVIDENCE / f"{surface}-tui"
    fj = d / "main.frames.json"
    if fj.exists():
        return next(iter(json.loads(fj.read_text())), "")
    return ""


def realpixel_entries() -> list:
    entries = []
    for side in sorted(REALPIXELS.glob("*.capture.json")):
        meta = json.loads(side.read_text())
        name = meta["name"]
        png = side.with_suffix(".png")
        surface = meta["surface"]
        entries.append({
            "asset": f"real-pixels/{png.name}",
            "kind": "real-pixel",
            "surface": surface,
            "scenario": name.rsplit("-", 1)[0] if name.endswith(("-dark", "-light")) else name,
            "theme": meta["theme"],
            "frame": "ready-state (anchors.json)",
            "grid": f"{meta['cols']}x{meta['rows']}",
            "fixture": fixture_digest(surface),
            "typescript_sha256": sha256_file(Path(meta["typescript"]))
            if Path(meta.get("typescript", "")).exists() else "missing",
            "image_sha256": sha256_file(png) if png.exists() else "missing",
            "captured_at": meta.get("captured_at", ""),
        })
    return entries


# Narrow-render source mapping (must match the renders committed in
# docs/readme-assets/tui-visual-v2/png/<surface>/narrow.png).
NARROW_SRC = {
    "artifacts": "narrow-05_w40.txt", "automations": "narrow-05_w40.txt",
    "checkpoints": "narrow-05_w40.txt", "controls": "narrow-06_w40.txt",
    "conversations": "narrow-05_w40.txt", "git": "narrow-01_w40.txt",
    "git-forge": "w40-01_home.txt", "handoff": "narrow-05_w40.txt",
    "inbox": "narrow-04_narrow_48.txt", "machines": "narrow-02_w40.txt",
    "mcp": "narrow-02_w40.txt", "projects": "narrow-04_w40_console.txt",
    "projects-scripts": "narrow-04_w40_console.txt",
    "secrets": "narrow-04_narrow_40.txt", "textgen": "narrow-04_w40.txt",
    "usage": "narrow-04_w40.txt",
}


def index_entries() -> list:
    entries = []
    pmap = payload_map()
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO,
                          capture_output=True, text=True).stdout.strip()
    for surface in [k for k in ANCHORS if not k.startswith("_")]:
        ev = EVIDENCE / f"{surface}-tui"
        frame = first_frame(surface)
        base = {
            "surface": surface,
            "fixture": fixture_digest(surface),
            "source_sha": head,
            "payload_sha": payload_sha(REPO / pmap[surface]),
        }
        for kind, rel, src in (
            ("console", f"png/{surface}/console.png",
             f"main-{frame}.txt" if frame else ""),
            ("narrow", f"png/{surface}/narrow.png",
             NARROW_SRC.get(surface, "")),
            ("ansi", f"png/{surface}/ansi.png", "main.typescript"),
        ):
            asset = INDEX / rel
            if not asset.exists():
                continue
            e = dict(base)
            e.update({
                "asset": f"tui-visual-v2/{rel}",
                "kind": kind,
                "scenario": "main" if kind != "narrow" else "narrow",
                "frame": frame if kind != "narrow" else src,
                "image_sha256": sha256_file(asset),
            })
            if kind == "ansi":
                e["frame"] = frame
                e["typescript_sha256"] = sha256_file(ev / "main.typescript") \
                    if (ev / "main.typescript").exists() else "missing"
            else:
                sfile = ev / src if src else None
                e["evidence_sha256"] = sha256_file(sfile) \
                    if sfile and sfile.exists() else "missing"
            entries.append(e)
    cmp_asset = INDEX / "png/git/compare.png"
    if cmp_asset.exists():
        entries.append({
            "asset": "tui-visual-v2/png/git/compare.png",
            "kind": "compare", "surface": "git", "scenario": "main",
            "frame": "05-compare",
            "image_sha256": sha256_file(cmp_asset),
            "evidence_sha256": sha256_file(EVIDENCE / "git-tui/main-05_compare.txt"),
            "fixture": fixture_digest("git"),
            "source_sha": head,
            "payload_sha": payload_sha(REPO / "plugins/git/bin/git"),
        })
    return entries


def main() -> int:
    rp = {"generated_from": "capture/manifest.py",
          "source_sha": subprocess.run(
              ["git", "rev-parse", "HEAD"], cwd=REPO,
              capture_output=True, text=True).stdout.strip(),
          "captures": realpixel_entries()}
    (REALPIXELS / "manifest.json").write_text(json.dumps(rp, indent=1) + "\n")
    ix = {"generated_from": "capture/manifest.py",
          "assets": index_entries()}
    (INDEX / "manifest.json").write_text(json.dumps(ix, indent=1) + "\n")
    print(f"real-pixels: {len(rp['captures'])} entries; "
          f"index: {len(ix['assets'])} entries")
    return 0


if __name__ == "__main__":
    sys.exit(main())
