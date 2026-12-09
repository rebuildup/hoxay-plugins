#!/usr/bin/env python3
"""Idle soak probe for native TUIs (#298 long-run resource check).

Spawns each command under a real PTY (120x40), drains output so the
child never blocks on a full PTY buffer, then samples RSS (KB) and
CPU% (cputime delta / wall delta) every --interval-s for --duration-s.
Emits a JSON document on stdout; per-plugin series plus a summary
(first/last/min/max RSS, mean CPU).

Usage:
  python3 scripts/perf/idle-soak_probe.py --duration-s 1800 \
    --label inbox -- inbox tui --label conversations -- conversations tui ...

Each --label NAME is followed by the command argv up to the next
--label or end of args.
"""

import argparse
import fcntl
import json
import os
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time


def parse_cputime(s: str) -> float:
    # ps cputime formats: [[dd-]hh:]mm:ss[.ff]
    days = 0.0
    if "-" in s:
        d, s = s.split("-", 1)
        days = float(d)
    parts = s.strip().split(":")
    secs = 0.0
    for p in parts:
        secs = secs * 60 + float(p)
    return days * 86400 + secs


def sample(pids):
    """Return {pid: (rss_kb, cputime_s)} via ps."""
    out = {}
    if not pids:
        return out
    cmd = ["ps", "-o", "pid=,rss=,time=", "-p", ",".join(str(p) for p in pids)]
    try:
        txt = subprocess.run(cmd, capture_output=True, text=True, timeout=10).stdout
    except Exception:
        return out
    for line in txt.splitlines():
        m = re.match(r"\s*(\d+)\s+(\d+)\s+(\S+)", line)
        if m:
            out[int(m.group(1))] = (int(m.group(2)), parse_cputime(m.group(3)))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--duration-s", type=float, default=1800)
    ap.add_argument("--interval-s", type=float, default=60)
    args, _unknown = ap.parse_known_args()

    # Cases are `--label NAME <cmd...>` sections; command argv runs until
    # the next --label. Global flags must precede the first --label.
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

    procs = []  # (label, pid, master_fd)
    for label, cmd in zip(labels, cmds):
        pid, fd = os.forkpty()
        if pid == 0:
            os.environ.setdefault("TERM", "xterm-256color")
            os.execvp(cmd[0], cmd)
            os._exit(127)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        # Non-blocking master: a select/readable race must never wedge
        # the soak loop on a blocking read().
        os.set_blocking(fd, False)
        procs.append((label, pid, fd))

    samples = []
    prev = {}
    start = time.time()
    deadline = start + args.duration_s
    next_sample = start
    try:
        while time.time() < deadline:
            now = time.time()
            # drain PTYs non-blocking so children never block on output
            for _, _, fd in procs:
                while True:
                    r, _, _ = select.select([fd], [], [], 0)
                    if not r:
                        break
                    try:
                        if not os.read(fd, 65536):
                            break
                    except (BlockingIOError, InterruptedError):
                        break
                    except OSError:
                        break
            if now >= next_sample:
                cur = sample([p for _, p, _ in procs])
                row = {"t": round(now - start, 1)}
                for label, pid, _ in procs:
                    if pid in cur:
                        rss, cpu_t = cur[pid]
                        if pid in prev:
                            dt = now - prev[pid][0]
                            dcpu = cpu_t - prev[pid][1]
                            cpu_pct = round(100.0 * dcpu / dt, 2) if dt > 0 else 0.0
                        else:
                            cpu_pct = None
                        row[label] = {"rss_kb": rss, "cpu_pct": cpu_pct}
                        prev[pid] = (now, cpu_t)
                    else:
                        row[label] = None
                samples.append(row)
                next_sample = now + args.interval_s
            time.sleep(0.5)
    finally:
        # SIGTERM all, then reap with continuous PTY drain — a TUI
        # blocked writing to an unread master wedges in uninterruptible
        # sleep ('E' state) until the master is drained (same failure
        # mode documented in key-latency_probe.py).
        for _, pid, _ in procs:
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
        reap_deadline = time.time() + 5.0
        pending = {p for _, p, _ in procs}
        fds = {p: fd for _, p, fd in procs}
        while pending and time.time() < reap_deadline:
            for pid in list(pending):
                try:
                    wpid, _, _ = os.wait4(pid, os.WNOHANG)
                    if wpid == pid:
                        pending.discard(pid)
                except (ChildProcessError, OSError):
                    pending.discard(pid)
            for pid in pending:
                fd = fds[pid]
                r, _, _ = select.select([fd], [], [], 0.02)
                if r:
                    try:
                        os.read(fd, 65536)
                    except OSError:
                        pass
        for pid in pending:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        for _, pid, fd in procs:
            try:
                os.close(fd)
            except OSError:
                pass
            reap_deadline = time.time() + 1.0
            while time.time() < reap_deadline:
                try:
                    wpid, _, _ = os.wait4(pid, os.WNOHANG)
                    if wpid == pid:
                        break
                except (ChildProcessError, OSError):
                    break
                time.sleep(0.02)

    # summary per label
    summary = {}
    for label, _, _ in procs:
        series = [s[label] for s in samples if s.get(label)]
        if not series:
            continue
        rss_vals = [s["rss_kb"] for s in series]
        cpu_vals = [s["cpu_pct"] for s in series if s["cpu_pct"] is not None]
        summary[label] = {
            "rss_first_kb": rss_vals[0],
            "rss_last_kb": rss_vals[-1],
            "rss_min_kb": min(rss_vals),
            "rss_max_kb": max(rss_vals),
            "rss_growth_kb": rss_vals[-1] - rss_vals[0],
            "cpu_pct_mean": round(sum(cpu_vals) / len(cpu_vals), 2) if cpu_vals else None,
            "cpu_pct_max": max(cpu_vals) if cpu_vals else None,
            "samples": len(series),
        }
    print(json.dumps({
        "duration_s": args.duration_s,
        "interval_s": args.interval_s,
        "pty": "40x120",
        "summary": summary,
        "samples": samples,
    }, indent=2))


if __name__ == "__main__":
    main()
