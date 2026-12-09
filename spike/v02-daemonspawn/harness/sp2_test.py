"""SP-2: PTY through daemon openpty + master fd relayed to client.

A scripted pseudo-terminal harness (pty module, no real terminal) plays the
user's terminal. Checks: /dev/tty works, line input, ^D/EOF, window-size change
(SIGWINCH + new size), ^C -> SIGINT to fg pgrp, child exit closes relay with
correct status. Optionally runs `opencode --help` / `claude --help` (help only).
"""
import fcntl
import os
import pty
import select
import shutil
import struct
import subprocess
import sys
import termios
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import CLIENT, WORKLOAD, Checker, Daemon  # noqa: E402

ck = Checker()
d = Daemon("sp2")


def set_winsize(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def read_until(fd, needle, timeout=15):
    """Read from master fd until needle seen (bytes) or EOF/timeout. Returns (data, found)."""
    data = b""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if needle and needle in data:
            return data, True
        r, _, _ = select.select([fd], [], [], 0.25)
        if fd in r:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                return data, needle in data
            if not chunk:
                return data, needle in data
            data += chunk
    return data, needle in data


def launch_pty(argv, rows=24, cols=80):
    master, slave = pty.openpty()
    set_winsize(slave, rows, cols)
    env = dict(os.environ)
    env["TERM"] = "xterm-256color"
    p = subprocess.Popen(
        [CLIENT, "pty", d.sock, str(rows), str(cols), "--"] + argv,
        stdin=slave, stdout=slave, stderr=slave,
        start_new_session=True, env=env, close_fds=True,
    )
    os.close(slave)
    return p, master


def finish(p, master, timeout=15):
    try:
        rc = p.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        p.kill()
        rc = p.wait(timeout=5)
    # drain whatever remains
    rest, _ = read_until(master, b"", timeout=1)
    os.close(master)
    return rc, rest


try:
    # --- check 1+2: /dev/tty open, line read, ^D -> EOF ---
    p, m = launch_pty([WORKLOAD, "tty-open"])
    data, ok = read_until(m, b"TTY_OPEN_OK")
    ck.check("sp2.devtty-open", ok, f"data={data[:120]!r}")
    os.write(m, b"hello-line\n")
    data2, ok2 = read_until(m, b"LINE:hello-line")
    ck.check("sp2.devtty-line", ok2, f"data={data2[:160]!r}")
    os.write(m, b"\x04")  # ^D at start of line -> read()==0
    data3, ok3 = read_until(m, b"TTY_EOF")
    ck.check("sp2.ctrlD-eof", ok3, f"data={data3[:120]!r}")
    rc, rest = finish(p, m)
    ck.check("sp2.ttyopen-exit0", rc == 0, f"rc={rc}")

    # --- check 3+4: window size change + ^C ---
    p, m = launch_pty([WORKLOAD, "tty-winch"], rows=24, cols=80)
    data, ok = read_until(m, b"SIZE 24 80")
    ck.check("sp2.initial-size", ok, f"data={data[:160]!r}")
    set_winsize(m, 40, 120)
    data2, ok2 = read_until(m, b"SIZE 40 120")
    ck.check("sp2.winch-new-size", ok2, f"data={data2[:200]!r} (client propagates TIOCSWINSZ; workload SIGWINCH -> new size)")
    os.write(m, b"\x03")  # ^C byte
    data3, ok3 = read_until(m, b"GOT_SIGINT")
    ck.check("sp2.ctrlC-sigint", ok3, f"data={data3[:160]!r}")
    t0 = time.time()
    rc, rest = finish(p, m, timeout=10)
    ck.check("sp2.exit-closes-relay-status42", rc == 42 and time.time() - t0 < 10,
             f"rc={rc} waited={time.time()-t0:.1f}s (relay closed promptly, status relayed)")

    # --- check 5 (optional CLI help, no prompts / no model calls) ---
    for name in ("opencode", "claude"):
        path = shutil.which(name)
        if not path:
            ck.skip(f"sp2.{name}-help", f"{name} not on PATH")
            continue
        p, m = launch_pty([path, "--help"], rows=50, cols=160)
        data, _ = read_until(m, b"", timeout=20)
        rc, rest = finish(p, m, timeout=10)
        data += rest
        text = data.decode(errors="replace").lower()
        looks_help = ("usage" in text) or ("options" in text) or ("--help" in text) or len(data) > 200
        ck.check(f"sp2.{name}-help-via-pty", rc == 0 and looks_help,
                 f"rc={rc} outlen={len(data)} head={data[:120]!r}")

    print("--- daemon log tail ---", flush=True)
    print("\n".join(d.log().splitlines()[-8:]), flush=True)
finally:
    d.cleanup()
sys.exit(ck.summary())
