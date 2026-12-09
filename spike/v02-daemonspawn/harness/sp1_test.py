"""SP-1: fd passing via SCM_RIGHTS (synthetic workloads).

Run: python3 -I sp1_test.py <disk-workdir>
The 256 MiB file lives in <disk-workdir> (never on tmpfs).
"""
import hashlib
import os
import signal
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import CLIENT, WORKLOAD, Checker, Daemon  # noqa: E402

ck = Checker()
WORK = sys.argv[1] if len(sys.argv) > 1 else "/tmp/opencode/vvds-sp1-work"
os.makedirs(WORK, exist_ok=True)
d = Daemon("sp1")
try:
    def run_client(extra_stdio=None, **kw):
        return subprocess.run(
            [CLIENT, "stdio", d.sock, "--", WORKLOAD] + [str(a) for a in kw.pop("args", [])],
            **kw,
        )

    # 1) 256 MiB binary round trip through `cat`
    SIZE = 256 * 1024 * 1024
    src = os.path.join(WORK, "in.bin")
    dst = os.path.join(WORK, "out.bin")
    h = hashlib.sha256()
    print(f"[sp1] generating {SIZE} bytes ...", flush=True)
    t0 = time.time()
    block = bytes(i % 251 for i in range(1 << 20))
    with open(src, "wb") as f:
        left = SIZE
        while left:
            n = min(left, len(block))
            f.write(block[:n])
            h.update(block[:n])
            left -= n
    want = h.hexdigest()
    with open(src, "rb") as fin, open(dst, "wb") as fout:
        r = subprocess.run(
            [CLIENT, "stdio", d.sock, "--", WORKLOAD, "cat"],
            stdin=fin, stdout=fout, stderr=subprocess.PIPE, timeout=180,
        )
    h2 = hashlib.sha256()
    with open(dst, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h2.update(chunk)
    ck.check("sp1.256MiB-cat-exit0", r.returncode == 0, f"rc={r.returncode} err={r.stderr[:200]!r}")
    ck.check("sp1.256MiB-sha256-match", h2.hexdigest() == want,
             f"want={want} got={h2.hexdigest()} ({time.time()-t0:.1f}s incl gen)")

    # 2) EOF propagation: close client stdin -> cat sees EOF, exits 0, output complete
    payload = bytes(range(256)) * 4096
    p = subprocess.Popen(
        [CLIENT, "stdio", d.sock, "--", WORKLOAD, "cat"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    out, err = p.communicate(payload, timeout=30)
    ck.check("sp1.eof-propagation", p.returncode == 0 and out == payload,
             f"rc={p.returncode} outlen={len(out)} err={err[:200]!r}")

    # 3) Reader closes early -> writer (workload cat) dies by SIGPIPE; client exits 128+13
    p = subprocess.Popen(
        [CLIENT, "stdio", d.sock, "--", WORKLOAD, "cat"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    write_err = []

    def writer():
        try:
            chunk = b"x" * 65536
            for _ in range(256):  # 16 MiB offered
                p.stdin.write(chunk)
                p.stdin.flush()
        except (BrokenPipeError, OSError) as e:
            write_err.append(repr(e))

    t = threading.Thread(target=writer, daemon=True)
    t.start()
    time.sleep(0.5)
    p.stdout.close()  # close the read end while workload is blocked writing
    rc = p.wait(timeout=30)
    t.join(timeout=10)
    try:
        p.stdin.close()
    except Exception:
        pass
    ck.check("sp1.sigpipe-early-close", rc == 128 + signal.SIGPIPE,
             f"client_rc={rc} expected={128+signal.SIGPIPE} writer_err={write_err[:1]}")

    # 4) exit codes 0..255 (sampled incl. boundaries)
    for code in [0, 1, 2, 3, 42, 99, 126, 127, 128, 200, 254, 255]:
        r = run_client(args=["exit", code], stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=30)
        ck.check(f"sp1.exit-{code}", r.returncode == code, f"rc={r.returncode}")

    # 5) death by each of 14 common signals -> client exits 128+sig exactly
    SIGNALS = ["HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE",
               "KILL", "USR1", "SEGV", "USR2", "PIPE", "TERM"]
    for name in SIGNALS:
        signum = getattr(signal, "SIG" + name)
        r = run_client(args=["signal", name], stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=30)
        ck.check(f"sp1.signal-{name}", r.returncode == 128 + signum,
                 f"rc={r.returncode} expected={128+signum}")

    # 6) argv with spaces / newline / non-UTF8 / empty preserved byte-exactly
    cli_b = os.fsencode(CLIENT)
    wl_b = os.fsencode(WORKLOAD)
    sock_b = os.fsencode(d.sock)
    extra = [b"with space", b"new\nline", b"\xff\xfe\x80binary", b"", b"--help", b"tab\there"]
    r = subprocess.run(
        [cli_b, b"stdio", sock_b, b"--", wl_b, b"argvhex"] + extra,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30,
    )
    got = {}
    for line in r.stdout.decode().splitlines():
        k, _, v = line.partition("=")
        got[int(k[5:-1])] = bytes.fromhex(v) if v else b""
    # workload argv[0]=workload path, argv[1]="argvhex", argv[2..]=extra
    ok = (
        r.returncode == 0
        and len(got) == 2 + len(extra)
        and got.get(0) == wl_b
        and got.get(1) == b"argvhex"
        and all(got.get(2 + i) == e for i, e in enumerate(extra))
    )
    ck.check("sp1.argv-bytes-preserved", ok,
             f"rc={r.returncode} got={got!r} err={r.stderr[:200]!r}")

    print("--- daemon log tail ---", flush=True)
    print("\n".join(d.log().splitlines()[-8:]), flush=True)
finally:
    d.cleanup()
    for f in ("in.bin", "out.bin"):
        try:
            os.unlink(os.path.join(WORK, f))
        except OSError:
            pass
sys.exit(ck.summary())
