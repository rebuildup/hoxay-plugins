#!/usr/bin/env python3
"""Windows idle soak probe for native TUIs (#298 long-run resource check).

Windows counterpart of idle-soak_probe.py: spawns each command under a
real ConPTY via pywinpty (40x120), drains output on a thread so the
child never blocks on a full buffer, then samples RSS (bytes) and CPU%
via psutil every --interval-s for --duration-s. Emits a JSON document
on stdout with the same shape as the POSIX probe.

Requires: pywinpty, psutil (pip install pywinpty psutil).

Usage:
  python windows-idle_soak_probe.py --duration-s 1800 \
    --label inbox -- C:\\path\\inbox.exe tui \
    --label git -- C:\\path\\git.exe tui
"""

import argparse
import json
import os
import sys
import threading
import time

import psutil
from winpty import PtyProcess


def drain(proc):
    """Continuously read PTY output so the child never blocks."""
    try:
        while proc.isalive():
            try:
                proc.read()
            except Exception:
                break
    except Exception:
        pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--duration-s", type=float, default=1800)
    ap.add_argument("--interval-s", type=float, default=60)
    args, _unknown = ap.parse_known_args()

    # Cases are `--label NAME <cmd...>` sections; argv runs until the
    # next --label. Global flags must precede the first --label.
    argv = sys.argv[1:]
    labels = []
    cmds = []
    i = 0
    while i < len(argv):
        if argv[i] == "--label":
            labels.append(argv[i + 1])
            j = i + 2
            cmd = []
            while j < len(argv) and argv[j] != "--label":
                cmd.append(argv[j])
                j += 1
            if cmd and cmd[0] == "--":
                cmd = cmd[1:]
            cmds.append(cmd)
            i = j
        else:
            i += 1

    procs = []  # (label, PtyProcess, psutil.Process, pid)
    for label, cmd in zip(labels, cmds):
        if not cmd:
            continue
        argv0 = cmd[0]
        argv_rest = cmd[1:]
        full = [argv0] + argv_rest
        try:
            pty = PtyProcess.spawn(full, dimensions=(40, 120))
        except Exception as e:
            print(f"spawn failed for {label}: {e}", file=sys.stderr)
            continue
        pid = pty.pid
        proc = psutil.Process(pid)
        # prime cpu_percent (first call returns 0.0)
        proc.cpu_percent(interval=None)
        t = threading.Thread(target=drain, args=(pty,), daemon=True)
        t.start()
        procs.append((label, pty, proc, pid))

    samples = []
    start = time.time()
    deadline = start + args.duration_s
    next_sample = start
    try:
        while time.time() < deadline:
            now = time.time()
            if now >= next_sample:
                row = {"t": round(now - start, 1)}
                for label, pty, proc, pid in procs:
                    try:
                        if not pty.isalive():
                            row[label] = None
                            continue
                        mi = proc.memory_info()
                        cpu = proc.cpu_percent(interval=None)
                        row[label] = {
                            "rss_kb": int(mi.rss / 1024),
                            "cpu_pct": round(cpu, 2),
                        }
                    except psutil.NoSuchProcess:
                        row[label] = None
                    except Exception:
                        row[label] = None
                samples.append(row)
                next_sample = now + args.interval_s
            time.sleep(min(1.0, max(0.0, next_sample - time.time())))
    finally:
        for _, pty, _, _ in procs:
            try:
                if pty.isalive():
                    pty.terminate()
            except Exception:
                pass
        # drain-while-reap
        time.sleep(2)

    series = {}
    for label, _, _, _ in procs:
        rows = [s[label] for s in samples if s.get(label)]
        if not rows:
            series[label] = {"samples": 0}
            continue
        rss = [r["rss_kb"] for r in rows]
        cpu = [r["cpu_pct"] for r in rows if r["cpu_pct"] is not None]
        series[label] = {
            "rss_first_kb": rss[0],
            "rss_last_kb": rss[-1],
            "rss_min_kb": min(rss),
            "rss_max_kb": max(rss),
            "rss_growth_kb": rss[-1] - rss[0],
            "cpu_pct_mean": round(sum(cpu) / len(cpu), 2) if cpu else None,
            "cpu_pct_max": round(max(cpu), 2) if cpu else None,
            "samples": len(rows),
        }

    print(json.dumps({
        "duration_s": args.duration_s,
        "interval_s": args.interval_s,
        "pty": "40x120",
        "platform": "windows",
        "summary": series,
        "samples": samples,
    }, indent=1))


if __name__ == "__main__":
    main()
