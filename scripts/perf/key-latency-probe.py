#!/usr/bin/env python3
"""Key->render latency probe for native TUIs (#298 budget: p95<=16ms, p99<=33ms).

Spawns a command under a real PTY (120x40), waits for --marker (data
usable), waits for output to go quiet, then alternates --key-a/--key-b
and measures, per keypress:

  first_byte_ms : send -> first response byte on the master fd
  settled_ms    : send -> timestamp of the last byte before the output
                  stream goes quiet for --quiet-ms (full frame flushed)

A keypress that produces no output within --key-timeout-ms is recorded
as a miss (e.g. navigation at a list boundary or on an empty list).

Usage:
  python3 scripts/perf/key-latency-probe.py --label inbox-tui-key \
    --samples 60 --warmup 5 --marker 'scope:inbox' \
    --key-a j --key-b k -- \
    env HERDR_SOCKET_PATH=... plugins/inbox/bin/inbox tui
"""

import argparse
import fcntl
import json
import os
import re
import select
import signal
import struct
import sys
import termios
import time

_ANSI_RE = re.compile(
    r"\x1b\[[0-9;?]*[ -/]*[@-~]"
    r"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    r"|\x1b[()][0-9A-B]"
    r"|\x1b[=>#][0-9]?"
    r"|\x1b."
)


def strip_ansi(data: bytes) -> str:
    return _ANSI_RE.sub("", data.decode("utf-8", errors="replace"))


def pct(sorted_vals, p):
    if not sorted_vals:
        return None
    idx = min(len(sorted_vals) - 1, max(0, -(-p * len(sorted_vals) // 100) - 1))
    return sorted_vals[idx]


def stats(vals):
    vals = sorted(v for v in vals if v is not None)
    if not vals:
        return {"n": 0}
    mean = sum(vals) / len(vals)
    var = sum((v - mean) ** 2 for v in vals) / len(vals)
    return {
        "n": len(vals),
        "min": round(vals[0], 2),
        "p50": round(pct(vals, 50), 2),
        "p95": round(pct(vals, 95), 2),
        "p99": round(pct(vals, 99), 2),
        "max": round(vals[-1], 2),
        "mean": round(mean, 2),
        "stdev": round(var ** 0.5, 2),
    }


def key_bytes(spec: str) -> bytes:
    return {"esc": b"\x1b", "enter": b"\r", "tab": b"\t", "space": b" "}.get(
        spec.lower(), spec.encode()
    )


def reap_child(pid, fd, timeout_s=3.0, drain_buf=None):
    """Best-effort bounded reap. A TUI blocked writing final output to a
    PTY whose master is no longer being read wedges in kernel exit
    ('E' state, SIGKILL-proof) — so keep draining the master while we
    wait, then SIGKILL and close as fallback."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            wpid, _, _ = os.wait4(pid, os.WNOHANG)
        except (ChildProcessError, OSError):
            break
        if wpid == pid:
            break
        r, _, _ = select.select([fd], [], [], 0.02)
        if r:
            try:
                chunk = os.read(fd, 65536)
                if drain_buf is not None:
                    drain_buf += chunk
                if not chunk:
                    break
            except OSError:
                break
    else:
        pass
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass
    time.sleep(0.1)
    try:
        os.close(fd)
    except OSError:
        pass
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline:
        try:
            wpid, _, _ = os.wait4(pid, os.WNOHANG)
        except (ChildProcessError, OSError):
            return
        if wpid == pid:
            return
        time.sleep(0.02)
    print(f"warning: child {pid} did not exit within timeout", file=sys.stderr)


def run_once(cmd, cols, rows, marker_re, timeout_s, settle_s, samples,
             key_a, key_b, quiet_ms, key_timeout_ms, burst_ms):
    pid, fd = os.forkpty()
    if pid == 0:
        os.environ.setdefault("TERM", "xterm-256color")
        os.execvp(cmd[0], cmd)
        os._exit(127)

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    t0 = time.monotonic_ns()
    buf = b""
    marker_at = None
    # Phase 1: wait for marker.
    deadline = t0 + int(timeout_s * 1e9)
    child_dead = False
    while time.monotonic_ns() < deadline and not child_dead:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                chunk = b""
            if not chunk:
                break
            buf += chunk
        wpid, _, _ = os.wait4(pid, os.WNOHANG)
        if wpid == pid:
            child_dead = True
        if marker_at is None and marker_re.search(strip_ansi(buf)):
            marker_at = time.monotonic_ns()
            break

    if marker_at is None:
        reap_child(pid, fd)
        return {"error": "marker not found", "output_bytes": len(buf)}

    # Phase 2: wait for output to go quiet (UI settled).
    quiet_ns = quiet_ms * 1e6
    last_byte = time.monotonic_ns()
    settle_deadline = last_byte + int(settle_s * 1e9)
    while time.monotonic_ns() < settle_deadline:
        r, _, _ = select.select([fd], [], [], 0.02)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                chunk = b""
            if not chunk:
                break
            buf += chunk
            last_byte = time.monotonic_ns()
        elif time.monotonic_ns() - last_byte > quiet_ns:
            break

    # Phase 3: alternate keys, measure per-keypress latency.
    # A "frame" = the burst of output immediately following the key;
    # the burst ends when output pauses for burst_ms. Periodic UI
    # ticks (e.g. a 100 ms status refresh) arrive well after the burst
    # and are not part of key->render latency.
    results = []
    ka, kb = key_bytes(key_a), key_bytes(key_b)
    burst_ns = burst_ms * 1e6
    for i in range(samples):
        key = ka if i % 2 == 0 else kb
        t_send = time.monotonic_ns()
        try:
            os.write(fd, key)
        except OSError:
            results.append({"miss": True})
            break
        first_byte = None
        burst_end = None
        resp_deadline = t_send + key_timeout_ms * 1e6
        while time.monotonic_ns() < resp_deadline:
            r, _, _ = select.select([fd], [], [], 0.002)
            if r:
                try:
                    chunk = os.read(fd, 65536)
                except OSError:
                    chunk = b""
                if not chunk:
                    break
                buf += chunk
                now = time.monotonic_ns()
                if first_byte is None:
                    first_byte = now
                burst_end = now
                # keep reading while chunks keep arriving; the burst
                # ends on the first >burst_ms gap (checked below)
                gap_deadline = now + burst_ns
                while time.monotonic_ns() < min(gap_deadline, resp_deadline):
                    r2, _, _ = select.select([fd], [], [], 0.002)
                    if not r2:
                        break
                    try:
                        c2 = os.read(fd, 65536)
                    except OSError:
                        c2 = b""
                    if not c2:
                        break
                    buf += c2
                    burst_end = time.monotonic_ns()
                    gap_deadline = burst_end + burst_ns
                break
            wpid, _, _ = os.wait4(pid, os.WNOHANG)
            if wpid == pid:
                break
        if first_byte is None:
            results.append({"miss": True})
        else:
            results.append({
                "first_byte_ms": round((first_byte - t_send) / 1e6, 3),
                "settled_ms": round((burst_end - t_send) / 1e6, 3),
            })
        # brief inter-key gap so samples are independent; drain any
        # in-flight ticker output so it can't be attributed to next key
        gap_end = time.monotonic_ns() + 30e6
        while time.monotonic_ns() < gap_end:
            r, _, _ = select.select([fd], [], [], 0.005)
            if r:
                try:
                    buf += os.read(fd, 65536)
                except OSError:
                    pass

    # quit: Esc then q then Ctrl-C, brief drain, then bounded reap
    for k in (b"\x1b", b"q", b"\x03"):
        try:
            os.write(fd, k)
        except OSError:
            pass
        time.sleep(0.15)
        wpid, _, _ = os.wait4(pid, os.WNOHANG)
        if wpid == pid:
            break
    reap_child(pid, fd)

    fb = [r["first_byte_ms"] for r in results if "first_byte_ms" in r]
    st = [r["settled_ms"] for r in results if "settled_ms" in r]
    return {
        "samples": len(results),
        "misses": sum(1 for r in results if r.get("miss")),
        "first_byte_ms": stats(fb),
        "settled_ms": stats(st),
        "fb_raw": fb,
        "st_raw": st,
        "output_bytes": len(buf),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--label", default="tui-key")
    ap.add_argument("--runs", type=int, default=1,
                    help="process spawns (samples are per spawn)")
    ap.add_argument("--samples", type=int, default=60,
                    help="keypresses measured per spawn")
    ap.add_argument("--warmup", type=int, default=1,
                    help="discarded spawns before measurement")
    ap.add_argument("--timeout", type=float, default=60.0)
    ap.add_argument("--settle", type=float, default=1.0,
                    help="max seconds to wait for initial quiet")
    ap.add_argument("--quiet-ms", type=int, default=100,
                    help="ms of output silence that ends initial settle")
    ap.add_argument("--burst-ms", type=int, default=50,
                    help="ms gap that ends a post-key output burst "
                         "(periodic UI ticks arrive later and are excluded)")
    ap.add_argument("--key-timeout-ms", type=int, default=2000,
                    help="ms without output before a keypress counts as miss")
    ap.add_argument("--cols", type=int, default=120)
    ap.add_argument("--rows", type=int, default=40)
    ap.add_argument("--marker", required=True, help="regex for data-usable")
    ap.add_argument("--key-a", default="j")
    ap.add_argument("--key-b", default="k")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    args = ap.parse_args()

    cmd = args.cmd
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        ap.error("no command")

    marker_re = re.compile(args.marker)

    for _ in range(args.warmup):
        run_once(cmd, args.cols, args.rows, marker_re, args.timeout,
                 args.settle, 4, args.key_a, args.key_b,
                 args.quiet_ms, args.key_timeout_ms, args.burst_ms)

    all_fb, all_st = [], []
    per_run = []
    for i in range(args.runs):
        r = run_once(cmd, args.cols, args.rows, marker_re, args.timeout,
                     args.settle, args.samples, args.key_a, args.key_b,
                     args.quiet_ms, args.key_timeout_ms, args.burst_ms)
        if "error" not in r:
            all_fb += r.pop("fb_raw")
            all_st += r.pop("st_raw")
        per_run.append(r)
        if "error" in r:
            print(f"run {i}: {r['error']}", file=sys.stderr)
            continue
        print(f"run {i}: samples={r['samples']} misses={r['misses']} "
              f"fb_p95={r['first_byte_ms'].get('p95')} "
              f"settled_p95={r['settled_ms'].get('p95')}", file=sys.stderr)

    summary = {
        "label": args.label,
        "command": " ".join(cmd),
        "keys": [args.key_a, args.key_b],
        "samples_per_run": args.samples,
        "runs": args.runs,
        "quiet_ms": args.quiet_ms,
        "burst_ms": args.burst_ms,
        "key_timeout_ms": args.key_timeout_ms,
        "budget": {"p95_ms": 16, "p99_ms": 33},
        "note": "first_byte = key write -> first response byte; settled = key write -> last byte of the post-key burst (gap > burst_ms ends it; periodic UI ticks excluded). misses = keypresses with no output within key_timeout (boundary/empty-list no-ops).",
        "first_byte_ms": stats(all_fb),
        "settled_ms": stats(all_st),
        "misses": sum(r.get("misses", 0) for r in per_run),
        "samples": sum(r.get("samples", 0) for r in per_run),
        "per_run": per_run,
    }
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
