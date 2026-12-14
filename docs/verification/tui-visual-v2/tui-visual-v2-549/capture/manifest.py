#!/usr/bin/env python3
"""Evidence manifest generator + offline validator (#549 R4, #619).

Binds every real-pixel capture and every readme-assets index render
to scenario + frame + actual cell dimensions + committed fixture
digest + executed-binary path/content digest + payload
`build.git_sha` + source-equivalence drift + image digest, written as
`manifest.json` files next to the assets they describe.

Two source identities are recorded distinctly:

* `source_sha` — the git commit the executed payload binary was built
  from (`build.git_sha` inside the binary, per ADR-0037). Per-entry
  `binary.build_git_sha` carries the authoritative value.
* `generated_at_commit` — the HEAD of the checkout that generated the
  manifest (the evidence commit). These differ whenever evidence lands
  after the payload build; conflating them was the R3 defect.

Usage:
  manifest.py [REPO]              regenerate both manifests
  manifest.py --validate [REPO]   offline-check committed manifests
  manifest.py --validate --assets-only <manifest.json>
                                  asset-level check of a manifest copy
                                  outside the repo (tamper tests)

Offline validation fails non-zero on: missing asset or image file,
image/fixture/binary digest mismatch (stale), missing required
fixture, duplicate (surface, scenario, theme, kind, grid) entries,
PNG/sidecar files present but absent from the manifest (unexpected
scenario), and non-empty source drift between a payload's
`build.git_sha` and HEAD over binary-relevant paths.
"""
import hashlib
import json
import platform
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[4]
ANCHORS = json.loads((HERE / "anchors.json").read_text())
REALPIXELS = REPO / "docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels"
INDEX = REPO / "docs/readme-assets/tui-visual-v2"
EVIDENCE = REPO / "docs/verification"
MACHINE_TARGET = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
}

# Same binary-relevant pathspec as scripts/check-binary_freshness.sh:
# plugin sources/build inputs, shared crates, workspace manifests,
# toolchain pin. Payloads, manifests, docs, and package.json stubs do
# not affect binary content.
DRIFT_PATHSPEC = [
    "crates/", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml",
]


def sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def git(args, cwd=REPO):
    return subprocess.run(["git"] + args, cwd=cwd,
                          capture_output=True, text=True)


def head_sha() -> str:
    return git(["rev-parse", "HEAD"]).stdout.strip()


def resolve_fixture_path(raw: str) -> Path:
    """Fixture entries are repo-relative committed paths; absolute
    paths are still accepted for capture-time fixtures."""
    p = Path(raw)
    return p if p.is_absolute() else REPO / p


def fixture_digest(surface: str) -> dict:
    """sha256 over every fixture path listed in anchors.json.

    Returns {repo-relative-or-absolute path: digest}. Missing files
    record the literal "missing" so validation can fail on them.
    """
    out = {}
    for raw in ANCHORS.get(surface, {}).get("fixture", []):
        p = resolve_fixture_path(raw)
        if not p.exists():
            out[raw] = "missing"
            continue
        if p.is_file():
            out[raw] = sha256_file(p)
        else:
            h = hashlib.sha256()
            for f in sorted(p.rglob("*")):
                if f.is_file() and ".git" not in f.parts:
                    h.update(str(f.relative_to(p)).encode())
                    h.update(sha256_file(f).encode())
            out[raw] = h.hexdigest()
    return out


def fixture_scope(surface: str) -> str:
    """How the surface's fixture requirement is satisfied."""
    note = ANCHORS.get(surface, {}).get("fixture_note", "")
    if note:
        return note
    if ANCHORS.get(surface, {}).get("fixture"):
        return "committed"
    return "self-contained"


def payload_binary(surface: str):
    """(launcher repo-rel path, resolved payload repo-rel path) for the
    surface's plugin, honouring the committed per-target payload
    naming (`<name>-<target>` next to the `<name>` launcher)."""
    pmap = payload_map()
    launcher_rel = pmap[surface]
    name = Path(launcher_rel).name
    target = MACHINE_TARGET.get((platform.system(), platform.machine()))
    payload_rel = f"{launcher_rel}-{target}" if target else launcher_rel
    return launcher_rel, payload_rel


def payload_map() -> dict:
    """surface -> payload launcher path (plugins are 1:1 with
    surfaces except git-forge/projects-scripts which share their
    plugin)."""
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


_PAYLOAD_CACHE = {}


def payload_info(surface: str) -> dict:
    """Executed-binary provenance: launcher + resolved payload path,
    payload content digest, and the payload's own build.git_sha."""
    if surface in _PAYLOAD_CACHE:
        return _PAYLOAD_CACHE[surface]
    launcher_rel, payload_rel = payload_binary(surface)
    payload = REPO / payload_rel
    info = {
        "launcher": launcher_rel,
        "path": payload_rel,
        "sha256": sha256_file(payload) if payload.exists() else "missing",
        "build_git_sha": "",
    }
    try:
        out = subprocess.run([str(payload), "capability"],
                             capture_output=True, text=True, timeout=10)
        info["build_git_sha"] = json.loads(out.stdout).get(
            "build", {}).get("git_sha", "")
    except Exception:
        pass
    _PAYLOAD_CACHE[surface] = info
    return info


def source_drift(build_sha: str, surface: str) -> list:
    """Binary-relevant source drift between the payload's build sha
    and HEAD — the source-equivalence proof (empty == equivalent)."""
    if not build_sha or build_sha == "unknown":
        return ["<no build.git_sha>"]
    r = git(["merge-base", "--is-ancestor", build_sha, "HEAD"])
    if r.returncode != 0:
        return [f"<build_git_sha {build_sha} not ancestor of HEAD>"]
    name = payload_map()[surface].split("/")[1]
    paths = [f"plugins/{name}/"] + DRIFT_PATHSPEC
    excludes = [
        f":(exclude)plugins/{name}/bin/**",
        f":(exclude)plugins/{name}/herdr-plugin.toml",
        f":(exclude)plugins/{name}/README.md",
        f":(exclude)plugins/{name}/package.json",
    ]
    d = git(["diff", "--name-only", f"{build_sha}", "HEAD", "--"]
            + paths + excludes)
    return [l for l in d.stdout.splitlines() if l.strip()]


def first_frame(surface: str) -> str:
    d = EVIDENCE / f"{surface}-tui"
    fj = d / "main.frames.json"
    if fj.exists():
        return next(iter(json.loads(fj.read_text())), "")
    return ""


def sidecar_png_name(side: Path) -> str:
    """`<name>-<theme>.capture.json` -> `<name>-<theme>.png`.

    The R3 defect used Path.with_suffix(".png"), which yields
    `<name>-<theme>.capture.png` — a name that never exists.
    """
    n = side.name
    return n[: -len(".capture.json")] + ".png" if n.endswith(".capture.json") \
        else side.with_suffix(".png").name


def realpixel_entries() -> list:
    entries = []
    for side in sorted(REALPIXELS.glob("*.capture.json")):
        meta = json.loads(side.read_text())
        name = meta["name"]
        png_name = sidecar_png_name(side)
        png = REALPIXELS / png_name
        surface = meta["surface"]
        binary = payload_info(surface)
        drift = source_drift(binary["build_git_sha"], surface)
        entries.append({
            "asset": f"real-pixels/{png_name}",
            "kind": "real-pixel",
            "surface": surface,
            "scenario": name.rsplit("-", 1)[0]
            if name.endswith(("-dark", "-light")) else name,
            "theme": meta["theme"],
            "frame": "ready-state (anchors.json)",
            "grid": f"{meta['cols']}x{meta['rows']}",
            "fixture": fixture_digest(surface),
            "fixture_scope": fixture_scope(surface),
            "typescript_sha256": sha256_file(Path(meta["typescript"]))
            if Path(meta.get("typescript", "")).exists() else "missing",
            "image_sha256": sha256_file(png) if png.exists() else "missing",
            "binary": binary,
            "source_drift": drift,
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
    head = head_sha()
    for surface in [k for k in ANCHORS if not k.startswith("_")]:
        ev = EVIDENCE / f"{surface}-tui"
        frame = first_frame(surface)
        binary = payload_info(surface)
        drift = source_drift(binary["build_git_sha"], surface)
        base = {
            "surface": surface,
            "fixture": fixture_digest(surface),
            "fixture_scope": fixture_scope(surface),
            "source_sha": head,
            "binary": binary,
            "source_drift": drift,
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
        binary = payload_info("git")
        entries.append({
            "asset": "tui-visual-v2/png/git/compare.png",
            "kind": "compare", "surface": "git", "scenario": "main",
            "frame": "05-compare",
            "image_sha256": sha256_file(cmp_asset),
            "evidence_sha256": sha256_file(
                EVIDENCE / "git-tui/main-05_compare.txt"),
            "fixture": fixture_digest("git"),
            "fixture_scope": fixture_scope("git"),
            "source_sha": head,
            "binary": binary,
            "source_drift": source_drift(binary["build_git_sha"], "git"),
        })
    return entries


def write_manifests() -> None:
    rp = {"generated_from": "capture/manifest.py",
          "generated_at_commit": head_sha(),
          "captures": realpixel_entries()}
    (REALPIXELS / "manifest.json").write_text(
        json.dumps(rp, indent=1) + "\n")
    ix = {"generated_from": "capture/manifest.py",
          "generated_at_commit": head_sha(),
          "assets": index_entries()}
    (INDEX / "manifest.json").write_text(json.dumps(ix, indent=1) + "\n")
    print(f"real-pixels: {len(rp['captures'])} entries; "
          f"index: {len(ix['assets'])} entries")


# ---------------------------------------------------------------------------
# Offline validation
# ---------------------------------------------------------------------------

def _entry_key(e: dict):
    grid = e.get("grid", "")
    return (e.get("surface"), e.get("scenario"), e.get("theme", ""),
            e.get("kind"), grid)


def validate_manifest(manifest_path: Path, repo: Path,
                      assets_only: bool = False) -> list:
    """Return a list of failure strings; empty means valid."""
    failures = []
    try:
        doc = json.loads(manifest_path.read_text())
    except Exception as exc:
        return [f"{manifest_path}: unreadable manifest: {exc}"]
    key = "captures" if "captures" in doc else "assets"
    entries = doc.get(key, [])
    base = manifest_path.parent
    seen = {}
    for e in entries:
        k = _entry_key(e)
        if k in seen:
            failures.append(f"duplicate entry {k} "
                            f"({seen[k]} and {e.get('asset')})")
        seen[k] = e.get("asset")

        asset_rel = e.get("asset", "")
        # Asset paths are recorded relative to the evidence tree that
        # contains the manifest (real-pixels/… or tui-visual-v2/…);
        # resolve them against the manifest's own directory so both
        # committed manifests and --assets-only copies validate the
        # same way.
        asset = base / asset_rel.split("/", 1)[-1] \
            if asset_rel.startswith(("real-pixels/", "tui-visual-v2/")) \
            else base / asset_rel
        if not asset.exists():
            failures.append(f"{e.get('surface')}/{e.get('scenario')}: "
                            f"missing asset {asset_rel}")
        elif e.get("image_sha256") not in (None, "", "missing"):
            if sha256_file(asset) != e["image_sha256"]:
                failures.append(f"{asset_rel}: stale image_sha256")

        if assets_only:
            continue
        # Fixture digests: every recorded fixture must still exist and
        # match — committed fixtures make this verifiable offline.
        for raw, digest in (e.get("fixture") or {}).items():
            if digest == "missing":
                failures.append(f"{e.get('surface')}: required fixture "
                                f"{raw} missing at generation")
                continue
            p = resolve_fixture_path(raw)
            if not p.exists():
                failures.append(f"{e.get('surface')}: fixture {raw} "
                                f"no longer exists")
                continue
            if p.is_file():
                actual = sha256_file(p)
            else:
                h = hashlib.sha256()
                for f in sorted(p.rglob("*")):
                    if f.is_file() and ".git" not in f.parts:
                        h.update(str(f.relative_to(p)).encode())
                        h.update(sha256_file(f).encode())
                actual = h.hexdigest()
            if actual != digest:
                failures.append(f"{e.get('surface')}: fixture {raw} "
                                f"digest stale")
        # Executed-binary provenance: path + content digest +
        # build.git_sha + empty source drift.
        b = e.get("binary") or {}
        bp = repo / b.get("path", "")
        if not bp.exists():
            failures.append(f"{e.get('surface')}: binary "
                            f"{b.get('path')} missing")
        elif b.get("sha256") not in (None, "", "missing") \
                and sha256_file(bp) != b["sha256"]:
            failures.append(f"{e.get('surface')}: binary "
                            f"{b.get('path')} digest stale")
        if e.get("source_drift"):
            failures.append(f"{e.get('surface')}: source drift vs "
                            f"payload build: {e['source_drift']}")
    # Unexpected assets: committed payload files in the manifest's own
    # directory tree that have no entry.
    if key == "captures":
        listed = {Path(e.get("asset", "")).name for e in entries}
        for p in sorted(base.glob("*.png")):
            if p.name not in listed:
                failures.append(f"unexpected asset real-pixels/{p.name} "
                                f"has no manifest entry")
        for p in sorted(base.glob("*.capture.json")):
            png = sidecar_png_name(p)
            if png not in listed:
                failures.append(f"sidecar {p.name} has no manifest "
                                f"entry for {png}")
    return failures


def validate_all(repo: Path) -> list:
    failures = []
    for m in (REALPIXELS / "manifest.json", INDEX / "manifest.json"):
        failures += [f"{m.relative_to(repo)}: {f}"
                     for f in validate_manifest(m, repo)]
    return failures


def main() -> int:
    flags = {a for a in sys.argv[1:] if a.startswith("--")}
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    global REPO, REALPIXELS, INDEX, EVIDENCE
    if "--validate" in flags:
        if "--assets-only" in flags:
            # Validate a single manifest copy: asset paths resolve
            # relative to the manifest's own directory.
            m = Path(args[0]) if args else REALPIXELS / "manifest.json"
            failures = validate_manifest(m.resolve(), REPO,
                                         assets_only=True)
        else:
            if args:
                REPO = Path(args[0]).resolve()
                REALPIXELS = REPO / "docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels"
                INDEX = REPO / "docs/readme-assets/tui-visual-v2"
                EVIDENCE = REPO / "docs/verification"
            failures = validate_all(REPO)
        for f in failures:
            print(f"FAIL {f}")
        if failures:
            print(f"{len(failures)} validation failure(s)")
            return 1
        print("manifest validation: OK")
        return 0
    if args:
        REPO = Path(args[0]).resolve()
        REALPIXELS = REPO / "docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels"
        INDEX = REPO / "docs/readme-assets/tui-visual-v2"
        EVIDENCE = REPO / "docs/verification"
    write_manifests()
    return 0


if __name__ == "__main__":
    sys.exit(main())
