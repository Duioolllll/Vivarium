#!/usr/bin/env python3
"""Vivarium S3 platform check: what this host can measure and enforce.

Standard library only. Read-only by default. With --functional it runs
short-lived experiments, and only beneath a delegated scope it owns, whose
name starts with 'ework-s3-' (same rule as cgroups.py). It never changes
root, systemd or WSL settings and never touches another process.

Run on Linux/WSL2:
  python3 spike/s3/probe_vivarium.py
  systemd-run --user --scope -p Delegate=yes --unit=ework-s3-probe-$$ \
    python3 spike/s3/probe_vivarium.py --functional \
    --report docs/spike-results/s3/$(date +%F)-vivarium-probe.json

Exit code: 0 = no required check failed, 1 = a required check failed, 2 = usage.
"""
import argparse
import datetime
import json
import os
import platform
import subprocess
import sys
import time
from pathlib import Path

CG = Path('/sys/fs/cgroup')
MIB = 1024 * 1024
PASS, FAIL, UNAVAILABLE, SKIPPED, INFO = 'PASS', 'FAIL', 'UNAVAILABLE', 'SKIPPED', 'INFO'

# Allocates N bytes and touches every page, so the memory is really charged.
ALLOC = (
    "import sys\n"
    "sys.stdin.readline()\n"
    "n = int(sys.argv[1])\n"
    "b = bytearray(n)\n"
    "b[::4096] = b'\\x01' * len(range(0, n, 4096))\n"
    "print('ready', flush=True)\n"
    "sys.stdin.readline()\n"
)

results = []


def record(check, status, detail='', required=False):
    results.append({'check': check, 'status': status, 'detail': str(detail), 'required': required})
    mark = ' (required)' if required and status == FAIL else ''
    print(f'[{status}] {check}: {detail}{mark}')


def read(path):
    try:
        return Path(path).read_text().strip()
    except OSError:
        return None


def write(path, value):
    """Return None on success, the error text otherwise."""
    try:
        Path(path).write_text(str(value))
        return None
    except OSError as error:
        return f'{type(error).__name__}: {error.strerror or error}'


def current_group():
    for line in (read('/proc/self/cgroup') or '').splitlines():
        if line.startswith('0::'):
            return CG / line[3:].lstrip('/')
    return None


def parse_meminfo(text):
    return dict((line.split(':', 1)[0], line.split(':', 1)[1].strip())
                for line in (text or '').splitlines() if ':' in line)


def psi_avg10(text, kind):
    for line in (text or '').splitlines():
        if line.startswith(kind + ' '):
            for field in line.split():
                if field.startswith('avg10='):
                    return float(field[6:])
    return None


def parse_flat_keyed(text):
    """Parse 'key value' lines such as memory.events or cgroup.events."""
    out = {}
    for line in (text or '').splitlines():
        parts = line.split()
        if len(parts) == 2:
            out[parts[0]] = parts[1]
    return out


def mem_current(group):
    value = read(group / 'memory.current')
    return int(value) if value and value.isdigit() else None


def mib(value):
    return f'{value // MIB}MiB' if value is not None else '?'


# ---------------------------------------------------------------- read-only

def check_host():
    release = platform.release()
    wsl = 'microsoft' in release.lower() or 'WSL_DISTRO_NAME' in os.environ
    meminfo = parse_meminfo(read('/proc/meminfo'))
    record('kernel', INFO, f'{release} (WSL2={wsl})')
    record('memory.total', INFO, meminfo.get('MemTotal', 'unknown'))
    if 'MemAvailable' in meminfo:
        record('meminfo.MemAvailable', PASS, meminfo['MemAvailable'], required=True)
    else:
        record('meminfo.MemAvailable', FAIL, 'missing: admission formula input A', required=True)
    swap = meminfo.get('SwapTotal', 'unknown')
    record('swap.total', INFO, f'{swap} (anon memory.reclaim needs swap)')
    if wsl:
        record('wsl.host_pressure', UNAVAILABLE,
               'Windows host memory pressure is not visible from the VM; .wslconfig limits apply')
    return wsl


def check_cgroup2():
    mounts = read('/proc/mounts') or ''
    unified = any(line.split()[1:3] == ['/sys/fs/cgroup', 'cgroup2']
                  for line in mounts.splitlines() if len(line.split()) > 2)
    if unified:
        record('cgroup2.unified', PASS, '/sys/fs/cgroup is cgroup2', required=True)
    else:
        hybrid = '/sys/fs/cgroup/unified cgroup2' in mounts
        detail = 'hybrid v1+v2 (cgroup v2 only at /sys/fs/cgroup/unified)' if hybrid else 'not cgroup2'
        record('cgroup2.unified', FAIL, detail, required=True)
    return unified


def check_psi():
    for resource, required in (('memory', True), ('cpu', False), ('io', False)):
        text = read(f'/proc/pressure/{resource}')
        if text is None:
            record(f'psi.{resource}', FAIL if required else UNAVAILABLE,
                   'not readable: kernel built without PSI or psi=0', required=required)
            continue
        some = psi_avg10(text, 'some')
        full = psi_avg10(text, 'full')
        record(f'psi.{resource}', PASS, f'some avg10={some} full avg10={full}', required=required)


def check_systemd_user():
    pid1 = (read('/proc/1/comm') or 'unknown').strip()
    if pid1 != 'systemd':
        record('systemd.pid1', FAIL, f'PID 1 is {pid1}; on WSL2 set [boot] systemd=true in /etc/wsl.conf',
               required=True)
        return
    record('systemd.pid1', PASS, 'systemd', required=True)
    try:
        out = subprocess.run(['systemctl', '--user', 'is-system-running'], capture_output=True,
                             text=True, timeout=8)
        state = (out.stdout or out.stderr).strip()
        status = PASS if state in ('running', 'degraded') else FAIL
        record('systemd.user_manager', status, state or f'exit={out.returncode}', required=True)
    except (OSError, subprocess.TimeoutExpired) as error:
        record('systemd.user_manager', FAIL, error, required=True)


def check_delegation(group):
    if group is None:
        record('cgroup.current', FAIL, '/proc/self/cgroup has no 0:: line', required=True)
        return None
    record('cgroup.current', INFO, group)
    owned = group.name.startswith('ework-s3-') and group.name.endswith('.scope')
    # When run from a plain shell, look at the user manager's delegated subtree instead.
    target = group
    if not owned:
        uid = os.getuid()
        candidate = CG / f'user.slice/user-{uid}.slice/user@{uid}.service'
        if candidate.exists():
            target = candidate
    controllers = set((read(target / 'cgroup.controllers') or '').split())
    for name, required in (('memory', True), ('pids', True), ('cpu', False), ('io', False)):
        if name in controllers:
            record(f'delegation.{name}', PASS, f'available at {target.name}', required=required)
        else:
            record(f'delegation.{name}', FAIL if required else UNAVAILABLE,
                   f'not delegated to {target.name}', required=required)
    return group if owned and os.access(group / 'cgroup.procs', os.W_OK) else None


# ---------------------------------------------------------------- functional

def run_in(group, nbytes, timeout=20):
    """Start a process, move it into group, then let it allocate nbytes."""
    proc = subprocess.Popen([sys.executable, '-c', ALLOC, str(nbytes)], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, text=True)
    error = write(group / 'cgroup.procs', proc.pid)
    if error:
        proc.kill()
        proc.wait()
        raise RuntimeError(f'move into {group.name} failed: {error}')
    proc.stdin.write('\n')
    proc.stdin.flush()
    deadline = time.monotonic() + timeout
    line = ''
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if line or proc.poll() is not None:
            break
    return proc, line.strip() == 'ready'


def wait_empty(group, seconds=5):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if not (read(group / 'cgroup.procs') or '').strip():
            return True
        time.sleep(0.1)
    return False


def cleanup(group, proc=None):
    if proc and proc.poll() is None:
        write(group / 'cgroup.freeze', 0)
        if write(group / 'cgroup.kill', 1):
            proc.kill()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    if group.exists():
        wait_empty(group)
        try:
            group.rmdir()
        except OSError:
            pass


def start_holder(root, name, nbytes):
    group = root / name
    group.mkdir(exist_ok=True)
    proc, ready = run_in(group, nbytes)
    if not ready:
        cleanup(group, proc)
        raise RuntimeError('allocator did not become ready')
    return group, proc


def test_freeze(root):
    """Freeze stops CPU but keeps memory (why memory pressure must not use freeze)."""
    group, proc = None, None
    try:
        group, proc = start_holder(root, 'vprobe-freeze', 96 * MIB)
        before = mem_current(group)
        error = write(group / 'cgroup.freeze', 1)
        deadline = time.monotonic() + 5
        while (parse_flat_keyed(read(group / 'cgroup.events')).get('frozen') != '1'
               and time.monotonic() < deadline):
            time.sleep(0.1)
        time.sleep(1)
        after = mem_current(group)
        frozen = parse_flat_keyed(read(group / 'cgroup.events')).get('frozen') == '1'
        kept = bool(before and after and after >= before * 0.9)
        record('behavior.freeze_keeps_memory', PASS if frozen and kept else FAIL,
               f'{error or ""}frozen={frozen} memory.current {mib(before)} -> {mib(after)} '
               '(design expects no release)')
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as problem:
        record('behavior.freeze_keeps_memory', FAIL, problem)
    finally:
        if group is not None:
            cleanup(group, proc)


def test_reclaim(root):
    """memory.reclaim on anon memory (needs swap to move pages anywhere)."""
    probe = root / 'manager' / 'memory.reclaim'
    if not probe.exists() and not (root / 'memory.reclaim').exists():
        record('behavior.memory_reclaim', UNAVAILABLE, 'memory.reclaim missing (kernel < 5.19)')
        return
    group, proc = None, None
    try:
        group, proc = start_holder(root, 'vprobe-reclaim', 96 * MIB)
        swap_max = read(group / 'memory.swap.max')
        start = mem_current(group)
        error = write(group / 'memory.reclaim', '32M')
        time.sleep(0.5)
        end = mem_current(group)
        freed = (start - end) if start is not None and end is not None else None
        swap_now = read(group / 'memory.swap.current')
        record('behavior.memory_reclaim', INFO,
               f'{error or "accepted"}; memory.current {mib(start)} -> {mib(end)} '
               f'(freed {mib(freed) if freed is not None and freed >= 0 else "~0"}), '
               f'memory.swap.max={swap_max} memory.swap.current={swap_now} '
               '(EAGAIN or ~0 means reclaim cannot help without swap)')
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as problem:
        record('behavior.memory_reclaim', FAIL, problem)
    finally:
        if group is not None:
            cleanup(group, proc)


def test_kill(root):
    """cgroup.kill removes the whole tree, including grandchildren."""
    group = root / 'vprobe-kill'
    group.mkdir(exist_ok=True)
    proc = None
    try:
        tree = ("import os, time\n"
                "for _ in range(3):\n"
                "    if os.fork() == 0:\n"
                "        if os.fork() == 0:\n"
                "            time.sleep(600)\n"
                "        time.sleep(600)\n"
                "print('ready', flush=True)\n"
                "time.sleep(600)\n")
        proc = subprocess.Popen([sys.executable, '-c', 'import sys; sys.stdin.readline(); exec(sys.argv[1])',
                                 tree], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        error = write(group / 'cgroup.procs', proc.pid)
        if error:
            raise RuntimeError(f'move into {group.name} failed: {error}')
        proc.stdin.write('\n')
        proc.stdin.flush()
        proc.stdout.readline()
        time.sleep(0.3)
        count = len((read(group / 'cgroup.procs') or '').split())
        error = write(group / 'cgroup.kill', 1)
        proc.wait(timeout=5)
        empty = wait_empty(group)
        record('behavior.cgroup_kill', PASS if error is None and empty and count >= 7 else FAIL,
               error or f'{count} processes before, ' + ('none left' if empty else 'processes remain'),
               required=True)
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as problem:
        record('behavior.cgroup_kill', FAIL, problem, required=True)
    finally:
        cleanup(group, proc)


def test_oom(root):
    """OOM stays inside the agent's cgroup and the probe keeps going."""
    group = root / 'vprobe-oom'
    group.mkdir(exist_ok=True)
    proc = None
    try:
        for name, value in (('memory.max', 64 * MIB), ('memory.oom.group', 1), ('memory.swap.max', 0)):
            if (group / name).exists():
                write(group / name, value)
        proc, ready = run_in(group, 160 * MIB)
        proc.wait(timeout=20)
        events = parse_flat_keyed(read(group / 'memory.events'))
        killed = int(events.get('oom_kill', 0))
        contained = not ready and killed >= 1
        record('behavior.oom_contained', PASS if contained else FAIL,
               f'oom_kill={killed}, allocator exit={proc.returncode}, probe still running', required=True)
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as problem:
        record('behavior.oom_contained', FAIL, problem, required=True)
    finally:
        cleanup(group, proc)


def functional(root):
    manager = root / 'manager'
    manager.mkdir(exist_ok=True)
    error = write(manager / 'cgroup.procs', os.getpid())
    if error:
        record('functional.setup', FAIL, f'cannot move probe into manager: {error}', required=True)
        return
    available = set((read(root / 'cgroup.controllers') or '').split())
    enabled = []
    for name in ('memory', 'pids', 'cpu', 'io'):
        if name in available and write(root / 'cgroup.subtree_control', f'+{name}') is None:
            enabled.append(name)
    record('functional.subtree_control', PASS if {'memory', 'pids'} <= set(enabled) else FAIL,
           f'enabled: {" ".join(enabled) or "none"}', required=True)
    if 'memory' not in enabled:
        return

    # Limits write and read back (the knobs the design relies on).
    group = root / 'vprobe-limits'
    group.mkdir(exist_ok=True)
    knobs = [('memory.high', 64 * MIB, True), ('memory.max', 128 * MIB, True),
             ('memory.oom.group', 1, True), ('memory.swap.max', 0, False), ('pids.max', 32, True),
             ('cpu.weight', 50, False), ('cpu.max', '50000 100000', False),
             ('io.weight', 'default 50', False)]
    for name, value, required in knobs:
        path = group / name
        if not path.exists():
            record(f'knob.{name}', FAIL if required else UNAVAILABLE, 'file missing', required=required)
            continue
        error = write(path, value)
        back = read(path)
        ok = error is None and back is not None and str(value) in back
        record(f'knob.{name}', PASS if ok else FAIL, error or f'read back {back!r}', required=required)
    for name, required in (('cgroup.kill', True), ('cgroup.freeze', True), ('memory.events', True),
                           ('memory.peak', False), ('memory.reclaim', False),
                           ('memory.pressure', False), ('cpu.pressure', False), ('io.pressure', False)):
        exists = (group / name).exists()
        record(f'file.{name}', PASS if exists else (FAIL if required else UNAVAILABLE),
               'present' if exists else 'missing', required=required)
    cleanup(group)

    test_freeze(root)
    test_reclaim(root)
    test_kill(root)
    test_oom(root)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--functional', action='store_true',
                        help='run owned experiments (needs an ework-s3-*.scope with Delegate=yes)')
    parser.add_argument('--report', help='write the results as JSON to this path')
    args = parser.parse_args()

    wsl = check_host()
    unified = check_cgroup2()
    check_psi()
    check_systemd_user()
    owned = check_delegation(current_group()) if unified else None

    if args.functional:
        if owned is None:
            record('functional', FAIL, 'not inside a writable ework-s3-*.scope; run it with '
                   'systemd-run --user --scope -p Delegate=yes --unit=ework-s3-probe-$$ ...', required=True)
        else:
            functional(owned)
    else:
        record('functional', SKIPPED, 'pass --functional to run the owned experiments')

    failed = [r['check'] for r in results if r['required'] and r['status'] == FAIL]
    summary = {'generated': datetime.datetime.now().astimezone().isoformat(timespec='seconds'),
               'kernel': platform.release(), 'wsl2': wsl, 'requiredFailed': failed, 'checks': results}
    if args.report:
        Path(args.report).parent.mkdir(parents=True, exist_ok=True)
        Path(args.report).write_text(json.dumps(summary, indent=2, ensure_ascii=False) + '\n')
        print(f'report: {args.report}')
    print(f'required failed: {len(failed)}' + (f' ({", ".join(failed)})' if failed else ''))
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
