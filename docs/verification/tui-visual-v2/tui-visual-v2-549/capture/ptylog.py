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

When PTYLOG_INJECT names a fifo, bytes written to it are forwarded
into the child's PTY input — the capture harness's keystroke channel
(TIOCSTI is not permitted on the child tty).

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


def fixed_winsize():
    """(rows, cols) from PTYLOG_ROWS/PTYLOG_COLS, else None."""
    try:
        rows = int(os.environ.get("PTYLOG_ROWS", "0"))
        cols = int(os.environ.get("PTYLOG_COLS", "0"))
    except ValueError:
        return None
    return (rows, cols) if rows > 0 and cols > 0 else None


def apply_winsize(fd):
    fixed = fixed_winsize()
    if fixed:
        rows, cols = fixed
        ws = struct.pack("4H", rows, cols, 0, 0)
    else:
        ws = outer_winsize()
    if ws:
        try:
            fcntl.ioctl(fd, termios.TIOCSWINSZ, ws)
        except OSError:
            pass


def disable_echo(fd):
    """Clear ECHO|ICANON on a tty fd.

    The window-side PTY (our stdin/stdout) inherits the shell's
    canonical+echo termios, and the child PTY starts life canonical+echo
    too until the TUI enters raw mode. The child TUI's mouse-report
    enable sequences pass through to the terminal emulator, which then
    delivers SGR mouse reports as input; with ECHO still set the line
    discipline echoes those bytes back and the emulator paints them as
    literal text — the `^[[<35;49;15M` leak seen in the round-3
    review. ISIG/OPOST stay enabled so signals and output
    post-processing keep working.
    """
    try:
        attrs = termios.tcgetattr(fd)
    except termios.error:
        return
    attrs[3] = attrs[3] & ~(termios.ECHO | termios.ICANON)
    try:
        termios.tcsetattr(fd, termios.TCSANOW, attrs)
        termios.tcflush(fd, termios.TCIFLUSH)
    except termios.error:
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
    disable_echo(fd)  # child PTY: no echo before the TUI sets raw mode
    disable_echo(0)   # our stdin tty (the window-side PTY)
    signal.signal(signal.SIGWINCH, on_winch)

    # Keystroke injection channel: O_RDWR keeps a writer end open so
    # select() only wakes on real payload, never on writer EOF.
    inject_fd = None
    inj_path = os.environ.get("PTYLOG_INJECT")
    if inj_path:
        try:
            inject_fd = os.open(
                inj_path, os.O_RDWR | os.O_NONBLOCK)
        except OSError:
            inject_fd = None

    ts = os.open(ts_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    fds = [0, fd]
    if inject_fd is not None:
        fds.append(inject_fd)
    stdin_open = True
    status = None
    while True:
        try:
            r, _, _ = select.select(fds, [], [])
        except InterruptedError:
            continue
        if inject_fd is not None and inject_fd in r:
            try:
                payload = os.read(inject_fd, 65536)
            except OSError:
                payload = b""
            if payload:
                try:
                    os.write(fd, payload)
                except OSError:
                    pass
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
