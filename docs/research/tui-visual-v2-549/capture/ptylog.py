#!/usr/bin/env python3
"""PTY passthrough + unbuffered typescript logger.

Runs `argv` under a fresh PTY (pty.fork), forwards our stdin to the
child and the child's output to our stdout, and appends every output
byte to a typescript file IMMEDIATELY (unlike BSD `script`, whose
log file is block-buffered and stays empty until flush/exit — that
buffering made live capture validation read stale frames).

Also propagates the outer terminal's window size into the child PTY
(at start and on SIGWINCH), records the child's exit status to
<exitfile>, and exits with the same status.

Usage: ptylog.py <typescript> <exitfile> -- argv...
"""
import fcntl
import os
import pty
import select
import signal
import struct
import sys
import termios


def outer_winsize():
    try:
        return fcntl.ioctl(0, termios.TIOCGWINSZ, struct.pack("4H", 0, 0, 0, 0))
    except OSError:
        return None


def apply_winsize(fd):
    ws = outer_winsize()
    if ws:
        try:
            fcntl.ioctl(fd, termios.TIOCSWINSZ, ws)
        except OSError:
            pass


def on_winch(_sig, _frame):
    if master_fd is not None:
        apply_winsize(master_fd)


master_fd = None


def main():
    global master_fd
    if len(sys.argv) < 5 or sys.argv[3] != "--":
        sys.exit("usage: ptylog.py <typescript> <exitfile> -- argv...")
    ts_path, exit_path, argv = sys.argv[1], sys.argv[2], sys.argv[4:]

    pid, fd = pty.fork()
    if pid == 0:
        os.execvp(argv[0], argv)
        os._exit(127)
    master_fd = fd

    apply_winsize(fd)
    signal.signal(signal.SIGWINCH, on_winch)

    ts = os.open(ts_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    fds = [0, fd]
    stdin_open = True
    status = None
    while True:
        try:
            r, _, _ = select.select(fds, [], [])
        except InterruptedError:
            continue
        if fd in r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                data = b""
            if not data:
                # PTY master EOF/EIO: child exited or closed its tty.
                try:
                    _done, status = os.waitpid(pid, 0)
                except ChildProcessError:
                    status = 0
                break
            try:
                os.write(1, data)
            except OSError:
                pass
            os.write(ts, data)
        if stdin_open and 0 in r:
            try:
                inp = os.read(0, 4096)
            except OSError:
                inp = b""
            if not inp:
                stdin_open = False
                fds.remove(0)
            else:
                try:
                    os.write(fd, inp)
                except OSError:
                    pass

    os.close(ts)
    if status is None:
        try:
            _done, status = os.waitpid(pid, 0)
        except ChildProcessError:
            status = 0
    code = os.waitstatus_to_exitcode(status)
    with open(exit_path, "w") as f:
        f.write(f"{code}\n")
    sys.exit(code)


if __name__ == "__main__":
    main()
