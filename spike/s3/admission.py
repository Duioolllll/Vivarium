#!/usr/bin/env python3
"""S3 admission scheduler and bounded Linux/WSL2 workload experiment.

Run inside a fresh, delegated ework-s3-adm-*.scope with --report PATH.
"""

import argparse
from contextlib import ExitStack, contextmanager
from dataclasses import asdict, dataclass
from datetime import datetime
from decimal import Decimal
import json
import os
from pathlib import Path
import platform
import signal
import subprocess
import sys
from threading import Lock
import time
from typing import Callable

if __package__:
    from .probe_vivarium import MIB, current_group, parse_flat_keyed, parse_meminfo
else:
    from probe_vivarium import MIB, current_group, parse_flat_keyed, parse_meminfo

MB = 1_000_000
PAYLOAD_BYTES = 224 * MIB
ALLOCATOR = r"""
import sys
import time

if sys.stdin.readline() != 'start\n':
    sys.exit(2)
data = bytearray(int(sys.argv[1]))
data[::4096] = b'\x01' * len(range(0, len(data), 4096))
time.sleep(float(sys.argv[2]))
"""


@dataclass(frozen=True)
class Config:
    headroom: float = 0.15
    default_estimate_mb: int = 1500
    max_agents: int = 8
    hard_limit_factor: float = 2.0


@dataclass(frozen=True)
class Job:
    job_id: str
    priority: str = 'background'
    expected_peak_bytes: int | None = None

    def __post_init__(self):
        if self.priority not in ('interactive', 'background'):
            raise ValueError(f'unknown priority: {self.priority}')
        if self.expected_peak_bytes is not None and self.expected_peak_bytes <= 0:
            raise ValueError('expected peak must be positive')


@dataclass
class Reservation:
    job: Job
    current_memory: Callable[[], int] | None = None


@dataclass(frozen=True)
class Usage:
    job_id: str
    r_bytes: int
    u_bytes: int
    remaining_bytes: int
    reserved: bool


@dataclass(frozen=True)
class Decision:
    job_id: str
    priority: str
    a_bytes: int
    h_bytes: Decimal
    running: tuple[Usage, ...]
    sum_bytes: int
    r_new_bytes: int
    available_for_new_bytes: Decimal
    memory_max_bytes: int
    reason: str

    @property
    def admitted(self):
        return self.reason == 'admitted'


class Admission:
    """Serialize admission and reserve each accepted job until its process exits."""

    def __init__(self, mem_total_bytes, mem_available, config=Config()):
        self.config = config
        self.headroom = Decimal(str(config.headroom)) * mem_total_bytes
        self.hard_limit_factor = Decimal(str(config.hard_limit_factor))
        self._mem_available = mem_available
        self._running: dict[str, Reservation] = {}
        self._queued: dict[str, Job] = {}
        self._lock = Lock()

    def submit(self, job):
        with self._lock:
            if job.job_id in self._running or job.job_id in self._queued:
                raise ValueError(f'job already known: {job.job_id}')
            self._queued[job.job_id] = job
            try:
                return self._decide(job)
            except (OSError, ValueError):
                del self._queued[job.job_id]
                raise

    def retry_next(self):
        with self._lock:
            if self._queued:
                return self._decide(self._next_job())
            return None

    def mark_started(self, job_id, current_memory):
        with self._lock:
            self._running[job_id].current_memory = current_memory

    def finish(self, job_id):
        with self._lock:
            del self._running[job_id]

    def evict(self, job_id):
        """Requeue a job after its process has been stopped."""
        with self._lock:
            self._queued[job_id] = self._running.pop(job_id).job

    def _next_job(self):
        return min(self._queued.values(), key=lambda job: job.priority != 'interactive')

    def _estimate(self, job):
        if job.expected_peak_bytes is not None:
            return job.expected_peak_bytes
        return self.config.default_estimate_mb * MB

    def _decide(self, job):
        running = []
        a = self._mem_available()
        for reservation in self._running.values():
            r = self._estimate(reservation.job)
            current_memory = reservation.current_memory
            u = current_memory() if current_memory is not None else 0
            running.append(Usage(reservation.job.job_id, r, u, max(0, r - u),
                                 current_memory is None))
        h = self.headroom
        remaining = sum(usage.remaining_bytes for usage in running)
        r_new = self._estimate(job)
        memory_max = int(r_new * self.hard_limit_factor)
        available_for_new = a - h - remaining
        fits_memory = available_for_new >= r_new

        if job != self._next_job():
            reason = 'queue_order'
        elif len(running) >= self.config.max_agents:
            reason = 'max_agents'
        elif not fits_memory:
            reason = 'memory'
        else:
            reason = 'admitted'
            self._running[job.job_id] = Reservation(job)
            del self._queued[job.job_id]

        return Decision(job.job_id, job.priority, a, h, tuple(running), remaining, r_new,
                        available_for_new, memory_max, reason)


def meminfo_bytes():
    info = parse_meminfo(Path('/proc/meminfo').read_text())
    return {key: int(info[key].split()[0]) * 1024
            for key in ('MemTotal', 'MemAvailable', 'SwapTotal')}


def mem_available():
    return meminfo_bytes()['MemAvailable']


@contextmanager
def delegated_scope():
    scope = current_group()
    if scope is None or not scope.name.startswith('ework-s3-adm-') or scope.suffix != '.scope':
        raise RuntimeError('run inside a fresh systemd user scope ework-s3-adm-*.scope '
                           'with Delegate=yes')
    procs = scope / 'cgroup.procs'
    pid = str(os.getpid())
    if procs.read_text().split() != [pid] or any(path.is_dir() for path in scope.iterdir()):
        raise RuntimeError(f'expected a fresh scope containing only this process: {scope}')
    if 'memory' not in (scope / 'cgroup.controllers').read_text().split():
        raise RuntimeError(f'memory controller not delegated to {scope}')

    manager = scope / 'manager'
    subtree_control = scope / 'cgroup.subtree_control'
    with ExitStack() as cleanup:
        manager.mkdir()
        cleanup.callback(manager.rmdir)
        (manager / 'cgroup.procs').write_text(pid)
        cleanup.callback(procs.write_text, pid)
        subtree_control.write_text('+memory')
        cleanup.callback(subtree_control.write_text, '-memory')
        yield scope


@contextmanager
def allocator(scope, decision, hold_seconds):
    group = scope / decision.job_id
    group.mkdir()
    try:
        (group / 'memory.max').write_text(str(decision.memory_max_bytes))
        limit = int((group / 'memory.max').read_text())
        command = [sys.executable, '-c', ALLOCATOR, str(PAYLOAD_BYTES), str(hold_seconds)]
        with subprocess.Popen(command, stdin=subprocess.PIPE, text=True) as process:
            try:
                (group / 'cgroup.procs').write_text(str(process.pid))
                # The different leaf has no previous charge and the worker has not allocated yet.
                yield group, process, limit
            finally:
                if process.poll() is None:
                    process.kill()
                process.wait(timeout=5)
    finally:
        group.rmdir()


def record_trial(scope, report):
    jobs = [Job(f'background-{i}') for i in range(1, 5)]
    jobs += [Job(f'interactive-{i}', 'interactive') for i in range(1, 3)]
    config = Config()
    admission = Admission(report['meminfo_start_bytes']['MemTotal'], mem_available, config)
    page_bytes = os.sysconf('SC_PAGE_SIZE')
    report.update(scope=str(scope), config=asdict(config), page_bytes=page_bytes,
                  payload_per_job_bytes=PAYLOAD_BYTES, jobs=[asdict(job) for job in jobs])
    active = {}
    now = time.monotonic
    origin = now()

    def record(kind, **fields):
        report['events'].append(dict(seconds=round(now() - origin, 6), kind=kind, **fields))

    def record_decision(decision, trigger):
        fields = asdict(decision)
        # Preserve exact fractional bytes for the two values involving headroom.
        fields['h_bytes'] = str(decision.h_bytes)
        fields['available_for_new_bytes'] = str(decision.available_for_new_bytes)
        record('decision', trigger=trigger, admitted=decision.admitted, **fields)
        print(f"{trigger} {decision.job_id}: {decision.reason} "
              f"(A={decision.a_bytes / MIB:.1f} MiB, Σ={decision.sum_bytes / MIB:.1f} MiB)",
              flush=True)

    def start(decision, workers):
        job_id = decision.job_id
        cleanup = ExitStack()
        workers.callback(cleanup.close)
        group, process, limit = cleanup.enter_context(allocator(scope, decision, 3))
        current = group / 'memory.current'

        def read_current():
            return int(current.read_text())

        active[job_id] = group, process, cleanup
        admission.mark_started(job_id, read_current)
        record('start', job_id=job_id, pid=process.pid, cgroup=str(group),
               requested_memory_max_bytes=decision.memory_max_bytes, memory_max_bytes=limit,
               memory_current_bytes=read_current())
        with process.stdin as stdin:
            stdin.write('start\n')

    with ExitStack() as workers:
        # Submit the whole burst before starting workers, so reservations compete with U=0.
        initial_admissions = []
        for job in jobs:
            decision = admission.submit(job)
            record_decision(decision, 'submit')
            if decision.admitted:
                initial_admissions.append(decision)
        for decision in initial_admissions:
            start(decision, workers)

        completed = 0
        next_retry = now()
        deadline = now() + 30
        while completed < len(jobs) and now() < deadline:
            record('sample', a_bytes=mem_available(),
                   memory_current_bytes={
                       job_id: int((group / 'memory.current').read_text())
                       for job_id, (group, _, _) in active.items()
                   })
            finished = False
            for job_id, (group, process, cleanup) in list(active.items()):
                if process.poll() is None:
                    continue
                events = parse_flat_keyed((group / 'memory.events').read_text())
                record('finish', job_id=job_id, returncode=process.returncode,
                       memory_events={key: int(value) for key, value in events.items()})
                cleanup.close()
                del active[job_id]
                admission.finish(job_id)
                completed += 1
                finished = True
            if finished or now() >= next_retry:
                decision = admission.retry_next()
                while decision is not None:
                    record_decision(decision, 'release' if finished else 'poll')
                    if not decision.admitted:
                        break
                    start(decision, workers)
                    decision = admission.retry_next()
                next_retry = now() + 0.5
            if completed < len(jobs):
                time.sleep(0.25)


def check_trial(report):
    events = report['events']
    submitted = [event for event in events if event.get('trigger') == 'submit']
    queued = [event['job_id'] for event in submitted if not event['admitted']]
    expected_queued_order = sorted(queued, key=lambda job_id: job_id.startswith('background'))
    starts = [event for event in events if event['kind'] == 'start']
    finishes = [event for event in events if event['kind'] == 'finish']
    samples = [event for event in events if event['kind'] == 'sample']
    first_finish = finishes[0]['seconds'] if finishes else float('inf')
    queued_starts = [event for event in starts if event['job_id'] in queued]
    job_ids = {job['job_id'] for job in report['jobs']}
    page_bytes = report['page_bytes']
    return {
        'burst_admitted_and_queued': 0 < len(queued) < len(job_ids),
        'queue_due_to_memory': any(event['reason'] == 'memory' for event in submitted),
        'queued_jobs_start_after_release': bool(queued_starts)
        and all(event['seconds'] >= first_finish for event in queued_starts),
        'interactive_first_then_fifo':
            any(job_id.startswith('interactive') for job_id in queued)
            and any(job_id.startswith('background') for job_id in queued)
            and [event['job_id'] for event in queued_starts] == expected_queued_order,
        'all_jobs_completed': {event['job_id'] for event in finishes} == job_ids
        and all(event['returncode'] == 0 and event['memory_events']['oom_kill'] == 0
                for event in finishes),
        'all_jobs_charged_payload': all(
            any(sample['memory_current_bytes'].get(job_id, 0) >= PAYLOAD_BYTES
                for sample in samples)
            for job_id in job_ids),
        'memory_max_read_back': {event['job_id'] for event in starts} == job_ids
        and all(event['memory_max_bytes'] == event['requested_memory_max_bytes']
                // page_bytes * page_bytes for event in starts),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--report', required=True, type=Path)
    args = parser.parse_args()
    report = dict(generated=datetime.now().astimezone().isoformat(timespec='seconds'),
                  kernel=platform.release(), meminfo_start_bytes=meminfo_bytes(), events=[])

    def terminate(signum, _frame):
        raise InterruptedError(f'received {signal.Signals(signum).name}')

    signal.signal(signal.SIGTERM, terminate)
    try:
        with delegated_scope() as scope:
            record_trial(scope, report)
        report['checks'] = check_trial(report)
        report['status'] = 'PASS' if all(report['checks'].values()) else 'FAIL'
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as exc:
        report.update(status='FAIL', error=f'{type(exc).__name__}: {exc}')
        print(report['error'], file=sys.stderr)
    report['meminfo_end_bytes'] = meminfo_bytes()
    args.report.write_text(json.dumps(report, indent=2, ensure_ascii=False) + '\n')
    print(f"{report['status']} {args.report}", flush=True)
    return 0 if report['status'] == 'PASS' else 1


if __name__ == '__main__':
    sys.exit(main())
