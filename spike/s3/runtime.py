"""Shared fixtures for the S3 experiments. Cgroup writes stay in the test scope."""
import argparse
from contextlib import contextmanager
from datetime import datetime
import json
import os
import platform
import signal
import subprocess
import sys
import time
from pathlib import Path

from .probe_vivarium import CG, MIB, current_group, parse_flat_keyed, parse_meminfo


def write(group, name, value, *, nonblocking=False):
    flags = os.O_WRONLY | (os.O_NONBLOCK if nonblocking else 0)
    fd = os.open(group / name, flags)
    try:
        os.write(fd, str(value).encode())
    finally:
        os.close(fd)


def read_int(group, name):
    return int((group / name).read_text())


def events(group, name="cgroup.events"):
    return {key: int(value) for key, value in
            parse_flat_keyed((group / name).read_text()).items()}


def populated(group):
    return events(group)["populated"] == 1


def wait_for(predicate, description, timeout=5):
    deadline = time.monotonic() + timeout
    while True:
        result = predicate()
        if result:
            return result
        if time.monotonic() >= deadline:
            raise TimeoutError(description)
        time.sleep(0.02)


def meminfo():
    return {key: int(value.split()[0]) * 1024 for key, value in
            parse_meminfo(Path("/proc/meminfo").read_text()).items()
            if value.endswith(" kB")}


def pressure(path):
    return {
        kind: {name: (int(value) if name == "total" else float(value))
               for name, value in (part.split("=") for part in fields)}
        for kind, *fields in map(str.split, path.read_text().splitlines())
    }


class Scope:
    """Owns every child group it creates, independently of experiment results."""

    def __enter__(self):
        self.root = current_group()
        if (self.root is None or not self.root.name.startswith("ework-s3-")
                or not self.root.name.endswith(".scope")):
            raise RuntimeError("run inside a dedicated ework-s3-*.scope with Delegate=yes")
        props = subprocess.check_output(
            ["systemctl", "--user", "show", "--property=ControlGroup,Delegate",
             self.root.name], text=True, timeout=5).splitlines()
        if ("Delegate=yes" not in props
                or f"ControlGroup=/{self.root.relative_to(CG)}" not in props
                or self.root.stat().st_uid != os.getuid()
                or (self.root / "cgroup.procs").read_text().split() != [str(os.getpid())]):
            raise RuntimeError("expected an owned delegated scope dedicated to this process")
        controllers = set((self.root / "cgroup.controllers").read_text().split())
        if not {"memory", "pids"} <= controllers:
            raise RuntimeError(f"memory/pids delegation unavailable: {sorted(controllers)}")
        self.manager = self.root / "manager"
        self.groups = []
        self.enabled = set()
        existing = set((self.root / "cgroup.subtree_control").read_text().split())
        self.manager.mkdir()
        try:
            write(self.manager, "cgroup.procs", os.getpid())
            for controller in sorted({"memory", "pids"} - existing):
                write(self.root, "cgroup.subtree_control", f"+{controller}")
                self.enabled.add(controller)
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise
        return self

    def group(self, name, memory_max, *, swap_max=None):
        if Path(name).name != name or name in {"", ".", ".."}:
            raise ValueError(name)
        group = self.root / name
        group.mkdir()
        self.groups.append(group)
        write(group, "memory.max", memory_max)
        write(group, "memory.oom.group", 1)
        write(group, "pids.max", 32)
        if swap_max is not None:
            write(group, "memory.swap.max", swap_max)
        return group

    def __exit__(self, *_):
        errors = []
        for group in reversed(self.groups):
            try:
                # Fixture cleanup uses only groups created by this Scope, never DB paths.
                if populated(group):
                    write(group, "cgroup.kill", 1)
                    wait_for(lambda: not populated(group), f"{group} still populated")
                group.rmdir()
            except (OSError, TimeoutError) as error:
                errors.append(str(error))
        try:
            for controller in sorted(self.enabled):
                write(self.root, "cgroup.subtree_control", f"-{controller}")
            write(self.root, "cgroup.procs", os.getpid())
            self.manager.rmdir()
        except OSError as error:
            errors.append(str(error))
        if errors:
            raise RuntimeError("scope cleanup: " + "; ".join(errors))


@contextmanager
def worker(*args, **kwargs):
    with subprocess.Popen(args, **kwargs) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=5)


def allocate(group, progress, initial_mib, limit_mib, interval=0.0):
    """Join the target before allocation and keep all faulted anonymous pages."""
    write(group, "cgroup.procs", os.getpid())
    chunks = []
    for used in range(8, limit_mib + 1, 8):
        chunk = bytearray(8 * MIB)
        chunk[::4096] = b"x" * (len(chunk) // 4096)
        chunks.append(chunk)
        if used >= initial_mib:
            progress.with_suffix(".tmp").write_text(str(used * MIB))
            progress.with_suffix(".tmp").replace(progress)
            time.sleep(interval)
    time.sleep(60)


def module_command(module, *args):
    return [sys.executable, "-B", "-m", f"spike.s3.{module}", *map(str, args)]


def run_experiment(experiment, *, needs_tmux=False):
    parser = argparse.ArgumentParser(description=experiment.__doc__)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    result = {"generated": datetime.now().astimezone().isoformat(timespec="seconds"),
              "kernel": platform.release(), "memory": meminfo(),
              "cpu_count": os.cpu_count()}
    if needs_tmux:
        import shutil
        tmux = shutil.which("tmux")
        if tmux is None:
            result.update(status="UNAVAILABLE", error="tmux missing; ownership and recovery skipped")
        else:
            result["tmux"] = subprocess.check_output([tmux, "-V"], text=True).strip()
    if "status" not in result:
        def interrupted(signum, _frame):
            raise KeyboardInterrupt(f"signal {signum}")

        old_term = signal.signal(signal.SIGTERM, interrupted)
        try:
            with Scope() as scope:
                result["scope"] = str(scope.root)
                experiment(scope, result)
        except (Exception, KeyboardInterrupt) as error:
            result.update(status="FAIL", error=f"{type(error).__name__}: {error}")
        else:
            result["status"] = "PASS" if all(result["checks"].values()) else "FAIL"
        finally:
            signal.signal(signal.SIGTERM, old_term)
    args.report.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n")
    print(f'{args.report}: {result["status"]} {result.get("error", result.get("checks", ""))}')
    return {"PASS": 0, "FAIL": 1, "UNAVAILABLE": 2}[result["status"]]


if __name__ == "__main__":
    allocate(Path(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3]),
             int(sys.argv[4]), float(sys.argv[5]))
