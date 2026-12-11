"""Shared helpers for the DaemonSpawn spike harnesses (SP-1/SP-2/SP-4).

Isolation (D78): every daemon gets a private XDG_RUNTIME_DIR / XDG_CONFIG_HOME /
XDG_STATE_HOME under $XDG_RUNTIME_DIR/vvtest-ds-<name>-XXXXXX and its own socket
+ status dir inside it. Nothing touches the user's vivarium daemon or config.
"""
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time

BIN = os.environ.get(
    "VVDS_BIN",
    os.path.expanduser("~/.cache/vivarium-build/v02-spike-daemonspawn/debug"),
)
DAEMON = os.path.join(BIN, "daemon")
CLIENT = os.path.join(BIN, "client")
WORKLOAD = os.path.join(BIN, "workload")


class Checker:
    def __init__(self):
        self.passed = 0
        self.failed = 0
        self.skipped = 0

    def check(self, name, ok, detail=""):
        if ok:
            self.passed += 1
            print(f"[PASS] {name} {detail}", flush=True)
        else:
            self.failed += 1
            print(f"[FAIL] {name} {detail}", flush=True)

    def skip(self, name, detail=""):
        self.skipped += 1
        print(f"[SKIP] {name} {detail}", flush=True)

    def summary(self):
        print(f"SUMMARY pass={self.passed} fail={self.failed} skip={self.skipped}", flush=True)
        return 1 if self.failed else 0


class Daemon:
    """Toy spike daemon in a private vvtest-* runtime dir."""

    def __init__(self, name, sock_name="sock", status_dir=None, prefix_cmd=(), env_override=None):
        parent = os.environ.get("XDG_RUNTIME_DIR", "/run/user/1000")
        self.root = tempfile.mkdtemp(prefix=f"vvtest-ds-{name}-", dir=parent)
        os.chmod(self.root, 0o700)
        self.sock = os.path.join(self.root, sock_name)
        self.status_dir = status_dir or os.path.join(self.root, "status")
        os.makedirs(self.status_dir, exist_ok=True)
        # Let systemd-run --user find the user bus from inside the private
        # runtime dir (SP-4 optional scope scenario).
        real_bus = os.path.join(parent, "bus")
        if os.path.exists(real_bus):
            try:
                os.symlink(real_bus, os.path.join(self.root, "bus"))
            except OSError:
                pass
        self.env = dict(os.environ)
        self.env["XDG_RUNTIME_DIR"] = self.root
        self.env["XDG_CONFIG_HOME"] = os.path.join(self.root, "config")
        self.env["XDG_STATE_HOME"] = os.path.join(self.root, "state")
        self.env.setdefault("TERM", "xterm-256color")
        if env_override:
            self.env.update(env_override)
        self.log_path = os.path.join(self.root, "daemon.log")
        self._logf = open(self.log_path, "wb")
        cmd = list(prefix_cmd) + [DAEMON, "serve", self.sock, self.status_dir]
        self.proc = subprocess.Popen(
            cmd, stdout=self._logf, stderr=subprocess.STDOUT, env=self.env
        )
        self.prefix_cmd = list(prefix_cmd)
        deadline = time.time() + 10
        while time.time() < deadline:
            if os.path.exists(self.sock):
                break
            if self.proc.poll() is not None:
                break
            time.sleep(0.05)
        if not os.path.exists(self.sock):
            raise RuntimeError(f"daemon did not create socket; log:\n{self.log()}")
        print(f"[daemon] pid={self.proc.pid} root={self.root} sock={self.sock}", flush=True)

    def log(self):
        self._logf.flush()
        try:
            with open(self.log_path) as f:
                return f.read()
        except OSError:
            return ""

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self._logf.close()

    def kill9(self):
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=5)

    def cleanup(self):
        self.stop()
        shutil.rmtree(self.root, ignore_errors=True)


def read_proc_ppid(pid):
    try:
        with open(f"/proc/{pid}/stat", "rb") as f:
            data = f.read()
        # comm may contain spaces/parens; ppid is field 4 overall.
        rest = data[data.rfind(b")") + 2:].split()
        return int(rest[1])
    except (OSError, ValueError, IndexError):
        return None


def find_supervisors():
    """[(pid, ppid)] for processes running our supervise mode."""
    out = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/cmdline", "rb") as f:
                cmd = f.read()
        except OSError:
            continue
        if b"supervise" in cmd and b"--status" in cmd:
            out.append((int(name), read_proc_ppid(int(name))))
    return out


def children_of(ppid):
    out = []
    for name in os.listdir("/proc"):
        if name.isdigit() and read_proc_ppid(int(name)) == ppid:
            out.append(int(name))
    return out


def pid_alive(pid):
    return os.path.exists(f"/proc/{pid}")


def wait_pid_gone(pid, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if not pid_alive(pid):
            return True
        time.sleep(0.1)
    return not pid_alive(pid)


def proc_cgroup(pid):
    try:
        with open(f"/proc/{pid}/cgroup") as f:
            return f.read().strip()
    except OSError as e:
        return f"<error {e}>"
