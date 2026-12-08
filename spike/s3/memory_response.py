#!/usr/bin/env python3
"""Measure memory responses in a fresh delegated ework-s3-*.scope."""

import argparse
from datetime import datetime
import errno
import json
import os
from pathlib import Path
import platform
import signal
import subprocess
import sys
import time

if __package__:
    from .probe_vivarium import CG, MIB, current_group, parse_flat_keyed, parse_meminfo
else:
    from probe_vivarium import CG, MIB, current_group, parse_flat_keyed, parse_meminfo


CAP = 512 * MIB
HARD_LIMIT = 640 * MIB
RATE = 32 * MIB
RECLAIM = 96 * MIB
WARMUP = 5
OBSERVE = 5
VARIANTS = ('high', 'reclaim', 'kill', 'freeze')

# Wait for cgroup placement before mapping memory. Touch every page, then leave
# completed chunks cold while allocating the next one.
ALLOCATOR = '''
import mmap
import sys
import time

if not sys.stdin.readline():
    sys.exit(1)
cap, rate = map(int, sys.argv[1:])
chunk = 2 * 1024 * 1024
pages = mmap.mmap(-1, cap, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
touch = b'\\x01' * (chunk // mmap.PAGESIZE)
for start in range(0, cap, chunk):
    end = start + chunk
    pages[start:end:mmap.PAGESIZE] = touch
    print(end, flush=True)
    time.sleep(chunk / rate)
while True:
    time.sleep(60)
'''


def parse_psi(text):
    """Keep both the moving averages and cumulative stall times in µs."""
    pressure = {}
    for line in text.splitlines():
        kind, *fields = line.split()
        pressure[kind] = {
            key: int(value) if key == 'total' else float(value)
            for key, value in (field.split('=', 1) for field in fields)
        }
    return {kind: pressure[kind] for kind in ('some', 'full')}


def mem_bytes(meminfo, field):
    value, unit = meminfo[field].split()
    if unit != 'kB':
        raise ValueError(f'{field}: expected kB, got {unit}')
    return int(value) * 1024


def progress_rate(start, end):
    elapsed = end['t_s'] - start['t_s']
    return (end['allocated_bytes'] - start['allocated_bytes']) / elapsed if elapsed > 0 else None


def summarize(variant, samples, action_start):
    before = [sample for sample in samples if sample['phase'] == 'before']
    after = [sample for sample in samples if sample['phase'] == 'after']
    reference = before[-1]

    def changes(sample):
        return {
            key: sample[key] - reference[key]
            for key in ('memory_current_bytes', 'memory_swap_current_bytes', 'mem_available_bytes',
                        'host_swap_free_bytes', 'allocated_bytes')
        } | {'high_events': sample['memory_events']['high'] - reference['memory_events']['high']}

    def first_seen(predicate):
        return next((round(sample['t_s'] - action_start, 6) for sample in after if predicate(sample)), None)

    memory_before = reference['memory_current_bytes']
    host_before = reference['mem_available_bytes']
    if variant == 'high':
        effect = 'first memory.events high increment'
        effect_s = first_seen(lambda s: s['memory_events']['high'] > reference['memory_events']['high'])
    elif variant in ('reclaim', 'reclaim_no_swap'):
        effect = 'memory.current drops by at least 90% of request'
        effect_s = first_seen(lambda s: memory_before - s['memory_current_bytes'] >= 0.9 * RECLAIM)
    elif variant == 'kill':
        effect = 'cgroup empty and memory.current drops by at least 90%'
        effect_s = first_seen(lambda s: s['cgroup_events']['populated'] == 0
                              and s['memory_current_bytes'] <= 0.1 * memory_before)
    else:
        effect = 'cgroup.events frozen=1'
        effect_s = first_seen(lambda s: s['cgroup_events']['frozen'] == 1)

    final = after[-1]
    return {
        'before_rate_bytes_s': progress_rate(before[0], reference),
        'after_rate_bytes_s': progress_rate(reference, final),
        'first_after_delta': changes(after[0]),
        'final_delta': changes(final),
        'lowest_memory_current_delta_bytes': min(changes(s)['memory_current_bytes'] for s in after),
        'highest_mem_available_delta_bytes': max(changes(s)['mem_available_bytes'] for s in after),
        'psi_total_delta_us': {
            source: {kind: final[source][kind]['total'] - reference[source][kind]['total']
                     for kind in ('some', 'full')}
            for source in ('system_memory_psi', 'cgroup_memory_psi')
        },
        'effect': effect,
        'effect_first_observed_s': effect_s,
        'eviction_host_half_return_first_observed_s': first_seen(
            lambda s: s['mem_available_bytes'] - host_before >= 0.5 * memory_before
        ) if variant == 'kill' else None,
    }


def read(path):
    return Path(path).read_text().strip()


def write(path, value):
    Path(path).write_text(str(value))


def host_sample():
    meminfo = parse_meminfo(read('/proc/meminfo'))
    return {
        'mem_available_bytes': mem_bytes(meminfo, 'MemAvailable'),
        'host_swap_free_bytes': mem_bytes(meminfo, 'SwapFree'),
        'system_memory_psi': parse_psi(read('/proc/pressure/memory')),
    }


def sample(group, phase, started, allocated):
    return {
        'phase': phase,
        't_s': round(time.monotonic() - started, 6),
        'allocated_bytes': allocated,
        'memory_current_bytes': int(read(group / 'memory.current')),
        'memory_swap_current_bytes': int(read(group / 'memory.swap.current')),
        'memory_events': {key: int(value) for key, value in
                          parse_flat_keyed(read(group / 'memory.events')).items()},
        'cgroup_events': {key: int(value) for key, value in
                          parse_flat_keyed(read(group / 'cgroup.events')).items()},
        'cgroup_memory_psi': parse_psi(read(group / 'memory.pressure')),
        **host_sample(),
    }


def action(group, variant, before):
    knobs = {
        'high': ('memory.high', before['memory_current_bytes']),
        'reclaim': ('memory.reclaim', RECLAIM),
        'reclaim_no_swap': ('memory.reclaim', RECLAIM),
        'kill': ('cgroup.kill', 1),
        'freeze': ('cgroup.freeze', 1),
    }
    knob, value = knobs[variant]
    started = time.monotonic()
    result = {'knob': knob, 'value': value, 'errno': None}
    try:
        write(group / knob, value)
    except OSError as error:
        result['errno'] = errno.errorcode.get(error.errno, error.errno)
        result['error'] = str(error)
    result['write_duration_s'] = round(time.monotonic() - started, 6)
    return started, result


def collect(proc, group, started, variant, trial):
    # Progress arrives as cumulative bytes of completely touched chunks.
    stream = proc.stdout.fileno()
    os.set_blocking(stream, False)
    pending = b''
    allocated = 0
    samples = trial['samples']

    def observe(phase):
        nonlocal pending, allocated
        try:
            pending += os.read(stream, 65536)
        except BlockingIOError:
            pass
        *lines, pending = pending.split(b'\n')
        if lines:
            allocated = int(lines[-1])
        samples.append(sample(group, phase, started, allocated))

    while True:
        observe('before')
        if proc.poll() is not None:
            raise RuntimeError(f'allocator exited during warmup ({proc.returncode})')
        if time.monotonic() - started >= WARMUP:
            break
        time.sleep(0.2)

    before = samples[-1]
    if not 0 < before['allocated_bytes'] < CAP:
        raise RuntimeError('allocator must be growing when the response is applied')
    action_at, outcome = action(group, variant, before)
    trial['action'] = {'t_s': round(action_at - started, 6), **outcome}

    while True:
        observe('after')
        elapsed = time.monotonic() - action_at
        if elapsed >= OBSERVE:
            break
        interval = 0.1 if elapsed < 1 else 0.25
        time.sleep(min(interval, OBSERVE - elapsed))

    trial['summary'] = summary = summarize(variant, samples, action_at - started)
    trial['allocator_exit_before_cleanup'] = proc.poll()
    final = samples[-1]
    expected_reclaim_error = variant.startswith('reclaim') and outcome['errno'] == 'EAGAIN'
    if outcome['errno'] is not None and not expected_reclaim_error:
        raise RuntimeError(outcome['error'])
    if final['memory_events']['oom'] or final['memory_events']['oom_kill']:
        raise RuntimeError('the allocator triggered the cgroup OOM path')
    if variant == 'kill':
        if proc.returncode != -signal.SIGKILL or final['cgroup_events']['populated'] != 0:
            raise RuntimeError('cgroup.kill did not evict the allocator')
    elif proc.returncode is not None:
        raise RuntimeError(f'allocator exited before cleanup ({proc.returncode})')
    if variant in ('high', 'freeze') and summary['effect_first_observed_s'] is None:
        raise RuntimeError(f'no observed effect: {summary["effect"]}')


def run_trial(root, variant, repeat, trial):
    group = root / f'{variant}-{repeat}'
    group.mkdir()
    proc = None
    try:
        try:
            write(group / 'memory.max', HARD_LIMIT)
            if variant == 'reclaim_no_swap':
                write(group / 'memory.swap.max', 0)
            trial['memory_swap_max'] = read(group / 'memory.swap.max')
            if variant == 'reclaim_no_swap' and trial['memory_swap_max'] != '0':
                raise RuntimeError('memory.swap.max did not read back as 0')
            trial['baseline'] = sample(group, 'idle', time.monotonic(), 0)
            proc = subprocess.Popen([sys.executable, '-c', ALLOCATOR, str(CAP), str(RATE)],
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            write(group / 'cgroup.procs', proc.pid)
            started = time.monotonic()
            proc.stdin.write(b'\n')
            proc.stdin.close()
            collect(proc, group, started, variant, trial)
            trial['status'] = 'PASS'
        except (KeyError, OSError, RuntimeError, ValueError) as error:
            trial.update(status='FAIL', error=str(error))
    finally:
        if proc is not None:
            try:
                proc.kill()
                proc.wait(timeout=5)
            finally:
                proc.stdout.close()
                proc.stdin.close()
        group.rmdir()
        trial['child_removed'] = True
    trial['after_cleanup'] = host_sample()


def run(report):
    root = current_group()
    if (root is None or not root.resolve().is_relative_to(CG) or
            not root.name.startswith('ework-s3-') or not root.name.endswith('.scope') or
            root.stat().st_uid != os.geteuid() or read(root / 'cgroup.procs').split() != [str(os.getpid())]):
        raise RuntimeError('run alone in a fresh owned ework-s3-*.scope with Delegate=yes')
    if 'memory' not in read(root / 'cgroup.controllers').split():
        raise RuntimeError(f'memory controller unavailable in {root}')
    report['scope'] = str(root)
    manager = root / 'memory-manager'
    manager.mkdir()
    moved = False
    enabled = False
    try:
        write(manager / 'cgroup.procs', os.getpid())
        moved = True
        write(root / 'cgroup.subtree_control', '+memory')
        enabled = True
        variants = [(variant, repeat) for repeat in range(1, 4) for variant in VARIANTS]
        for variant, repeat in variants + [('reclaim_no_swap', 1)]:
            trial = {'variant': variant, 'repeat': repeat, 'status': 'FAIL', 'samples': []}
            report['trials'].append(trial)
            run_trial(root, variant, repeat, trial)
            print(f'[{trial["status"]}] {variant} {repeat} {trial.get("error", "")}'.rstrip(), flush=True)
    finally:
        try:
            if enabled:
                write(root / 'cgroup.subtree_control', '-memory')
        finally:
            if moved:
                write(root / 'cgroup.procs', os.getpid())
            manager.rmdir()
    report['manager_removed'] = True


def stop(signum, _frame):
    raise KeyboardInterrupt(f'interrupted by {signal.Signals(signum).name}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--report', type=Path, help='save raw samples and summary as JSON')
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, stop)
    meminfo = parse_meminfo(read('/proc/meminfo'))
    report = {
        'started': datetime.now().astimezone().isoformat(timespec='seconds'),
        'kernel': platform.release(),
        'cpu_count': os.cpu_count(),
        'memory_total_bytes': mem_bytes(meminfo, 'MemTotal'),
        'swap_total_bytes': mem_bytes(meminfo, 'SwapTotal'),
        'allocation_cap_bytes': CAP,
        'memory_max_bytes': HARD_LIMIT,
        'target_allocation_bytes_s': RATE,
        'reclaim_request_bytes': RECLAIM,
        'warmup_s': WARMUP,
        'observation_s': OBSERVE,
        'trials': [],
    }
    try:
        run(report)
    except (KeyError, OSError, RuntimeError, ValueError, subprocess.TimeoutExpired, KeyboardInterrupt) as error:
        report['error'] = str(error) or type(error).__name__
        print(f'[FAIL] {report["error"]}', file=sys.stderr, flush=True)
    report['finished'] = datetime.now().astimezone().isoformat(timespec='seconds')
    failed = sum(trial['status'] != 'PASS' for trial in report['trials'])
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + '\n')
        print(f'report: {args.report}')
    print(f'trials: {len(report["trials"])}, failures: {failed}')
    return int(bool(failed or 'error' in report))


if __name__ == '__main__':
    sys.exit(main())
