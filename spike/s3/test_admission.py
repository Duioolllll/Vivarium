from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from threading import Barrier
import unittest

from spike.s3.admission import Admission, Config, Job, MB


class AdmissionTests(unittest.TestCase):
    def test_design_example(self):
        total = 16_000 * MB
        free_without_agents = 12_000 * MB
        peak = 2_500 * MB
        used = {}
        scheduler = Admission(total, lambda: free_without_agents - sum(used.values()))

        decisions = []
        for index in range(6):
            name = f'job-{index}'
            decision = scheduler.submit(Job(name, expected_peak_bytes=peak))
            decisions.append(decision)
            if decision.admitted:
                # Simulate the agent reaching R. MemAvailable drops by the same amount.
                used[name] = peak
                scheduler.mark_started(name, lambda name=name: used[name])

        self.assertEqual([d.admitted for d in decisions], [True] * 3 + [False] * 3)
        first, fourth = decisions[0], decisions[3]
        self.assertEqual(first.h_bytes, 2_400 * MB)
        self.assertEqual(first.available_for_new_bytes, 9_600 * MB)
        self.assertEqual(fourth.a_bytes, 4_500 * MB)
        self.assertEqual(fourth.sum_bytes, 0)
        self.assertEqual(fourth.available_for_new_bytes, 2_100 * MB)
        self.assertEqual(fourth.reason, 'memory')

    def test_back_to_back_requests_count_reservation_at_zero_use(self):
        scheduler = Admission(8_000 * MB, lambda: 3_200 * MB)

        first = scheduler.submit(Job('first'))
        second = scheduler.submit(Job('second'))

        self.assertTrue(first.admitted)
        self.assertEqual(first.r_new_bytes, 1_500 * MB)
        self.assertEqual(first.memory_max_bytes, 3_000 * MB)
        self.assertFalse(second.admitted)
        self.assertEqual(second.reason, 'memory')
        self.assertEqual(second.sum_bytes, first.r_new_bytes)
        self.assertEqual(second.running[0].u_bytes, 0)
        self.assertTrue(second.running[0].reserved)

    def test_simultaneous_requests_can_only_reserve_one_job(self):
        scheduler = Admission(8_000 * MB, lambda: 3_200 * MB)
        ready = Barrier(2)

        def submit(name):
            ready.wait(timeout=5)
            return scheduler.submit(Job(name))

        with ThreadPoolExecutor(max_workers=2) as pool:
            decisions = list(pool.map(submit, ['first', 'second']))

        self.assertCountEqual([decision.reason for decision in decisions], ['admitted', 'memory'])

    def test_interactive_first_and_fifo_within_priority(self):
        scheduler = Admission(10_000 * MB, lambda: 3_000 * MB)
        self.assertTrue(scheduler.submit(Job('running')).admitted)
        queued = [Job('bg-1'), Job('ui-1', 'interactive'),
                  Job('bg-2'), Job('ui-2', 'interactive')]
        for job in queued:
            self.assertFalse(scheduler.submit(job).admitted)
        scheduler.finish('running')

        for expected in ('ui-1', 'ui-2', 'bg-1', 'bg-2'):
            decision = scheduler.retry_next()
            self.assertEqual(decision.job_id, expected)
            self.assertTrue(decision.admitted)
            scheduler.finish(expected)
        self.assertIsNone(scheduler.retry_next())

    def test_usage_above_estimate_cannot_credit_other_reservations(self):
        available = 4_000 * MB
        scheduler = Admission(8_000 * MB, lambda: available)
        self.assertTrue(scheduler.submit(Job('over', expected_peak_bytes=1_000 * MB)).admitted)
        scheduler.mark_started('over', lambda: 1_400 * MB)
        available = 2_600 * MB
        self.assertTrue(scheduler.submit(Job('warming', expected_peak_bytes=800 * MB)).admitted)
        scheduler.mark_started('warming', lambda: 200 * MB)
        available = 2_400 * MB

        decision = scheduler.submit(Job('new', expected_peak_bytes=700 * MB))

        self.assertEqual([usage.remaining_bytes for usage in decision.running], [0, 600 * MB])
        self.assertEqual(decision.sum_bytes, 600 * MB)
        self.assertEqual(decision.available_for_new_bytes, 600 * MB)
        self.assertEqual(decision.reason, 'memory')

    def test_evicted_job_must_pass_same_formula_to_resume(self):
        available = 3_100 * MB
        scheduler = Admission(8_000 * MB, lambda: available)
        job = Job('evicted', 'interactive', expected_peak_bytes=1_800 * MB)
        self.assertTrue(scheduler.submit(job).admitted)
        scheduler.mark_started(job.job_id, lambda: 1_600 * MB)
        scheduler.evict(job.job_id)

        available = 2_999 * MB
        denied = scheduler.retry_next()
        self.assertEqual(denied.reason, 'memory')
        self.assertEqual(denied.running, ())
        self.assertEqual(denied.priority, job.priority)
        self.assertEqual(denied.r_new_bytes, job.expected_peak_bytes)

        available = 3_000 * MB
        resumed = scheduler.retry_next()
        self.assertTrue(resumed.admitted)
        self.assertEqual(resumed.available_for_new_bytes, resumed.r_new_bytes)
        followup = scheduler.submit(Job('other'))
        self.assertEqual(followup.sum_bytes, job.expected_peak_bytes)
        self.assertEqual(followup.running[0].u_bytes, 0)

    def test_max_agents_and_configured_hard_limit(self):
        scheduler = Admission(8_000 * MB, lambda: 7_000 * MB,
                              Config(max_agents=1, hard_limit_factor=2.5))
        first = scheduler.submit(Job('first', expected_peak_bytes=800 * MB))
        second = scheduler.submit(Job('second'))

        self.assertTrue(first.admitted)
        self.assertEqual(first.memory_max_bytes, 2_000 * MB)
        self.assertGreaterEqual(second.available_for_new_bytes, second.r_new_bytes)
        self.assertEqual(second.reason, 'max_agents')
        scheduler.finish('first')
        self.assertTrue(scheduler.retry_next().admitted)

    def test_fractional_headroom_is_used_at_boundary(self):
        scheduler = Admission(101, lambda: 25)
        decision = scheduler.submit(Job('new', expected_peak_bytes=10))
        self.assertEqual(decision.h_bytes, Decimal('15.15'))
        self.assertEqual(decision.available_for_new_bytes, Decimal('9.85'))
        self.assertEqual(decision.reason, 'memory')

    def test_failed_memory_read_leaves_submission_retryable(self):
        scheduler = Admission(8_000 * MB, lambda: 6_000 * MB)
        self.assertTrue(scheduler.submit(Job('running')).admitted)

        def unavailable():
            raise OSError('memory.current unavailable')

        scheduler.mark_started('running', unavailable)
        job = Job('new')
        with self.assertRaisesRegex(OSError, 'memory.current unavailable'):
            scheduler.submit(job)

        scheduler.mark_started('running', lambda: 400 * MB)
        self.assertTrue(scheduler.submit(job).admitted)


if __name__ == '__main__':
    unittest.main()
