import unittest

from spike.s3.memory_response import MIB, RECLAIM, mem_bytes, parse_psi, progress_rate, summarize


class ParsingTests(unittest.TestCase):
    def test_meminfo_kib_to_bytes(self):
        self.assertEqual(mem_bytes({'MemAvailable': '32768 kB'}, 'MemAvailable'), 32 * MIB)
        with self.assertRaises(ValueError):
            mem_bytes({'MemAvailable': '32768 B'}, 'MemAvailable')

    def test_psi_preserves_scope_and_counter_precision(self):
        pressure = parse_psi(
            'some avg10=0.31 avg60=1.20 avg300=2.00 total=9007199254740993\n'
            'full avg10=0.11 avg60=0.70 avg300=1.10 total=17\n'
        )
        self.assertEqual(pressure['some']['total'], 9007199254740993)
        self.assertEqual(pressure['full'], {'avg10': 0.11, 'avg60': 0.70, 'avg300': 1.10, 'total': 17})


def reading(t, phase, allocated, resident, available, *, swap=0, high=0, populated=1, frozen=0):
    return {
        't_s': t,
        'phase': phase,
        'allocated_bytes': allocated * MIB,
        'memory_current_bytes': resident * MIB,
        'memory_swap_current_bytes': swap * MIB,
        'mem_available_bytes': available * MIB,
        'host_swap_free_bytes': (2048 - swap) * MIB,
        'memory_events': {'high': high},
        'cgroup_events': {'populated': populated, 'frozen': frozen},
        'system_memory_psi': {'some': {'total': int(100 * t)}, 'full': {'total': int(10 * t)}},
        'cgroup_memory_psi': {'some': {'total': int(50 * t)}, 'full': {'total': int(25 * t)}},
    }


class StatisticsTests(unittest.TestCase):
    def setUp(self):
        self.before = [reading(0, 'before', 0, 3, 4096), reading(5, 'before', 160, 163, 3936)]

    def test_progress_rate_at_same_time_is_unavailable(self):
        self.assertIsNone(progress_rate(self.before[0], self.before[0]))

    def test_high_uses_counter_and_post_window_rate(self):
        samples = self.before + [reading(5.125, 'after', 164, 167, 3930, high=1),
                                 reading(10, 'after', 180, 150, 3950, swap=33, high=7)]
        result = summarize('high', samples, 5)
        self.assertEqual(result['before_rate_bytes_s'], 32 * MIB)
        self.assertEqual(result['after_rate_bytes_s'], 4 * MIB)
        self.assertEqual(result['effect_first_observed_s'], 0.125)
        self.assertEqual(result['final_delta']['high_events'], 7)
        self.assertEqual(result['psi_total_delta_us']['cgroup_memory_psi'], {'some': 250, 'full': 125})

    def test_reclaim_keeps_immediate_release_and_later_refill(self):
        samples = self.before + [reading(5.125, 'after', 162, 67, 4032, swap=96),
                                 reading(10, 'after', 320, 227, 3872, swap=96)]
        result = summarize('reclaim', samples, 5)
        self.assertEqual(result['lowest_memory_current_delta_bytes'], -RECLAIM)
        self.assertEqual(result['first_after_delta']['memory_swap_current_bytes'], RECLAIM)
        self.assertEqual(result['final_delta']['memory_current_bytes'], 64 * MIB)
        self.assertEqual(result['effect_first_observed_s'], 0.125)
        self.assertIsNone(result['eviction_host_half_return_first_observed_s'])

    def test_no_swap_can_finish_without_meeting_reclaim_threshold(self):
        result = summarize('reclaim_no_swap', self.before + [reading(5.125, 'after', 164, 166, 3934)], 5)
        self.assertIsNone(result['effect_first_observed_s'])
        self.assertEqual(result['first_after_delta']['memory_swap_current_bytes'], 0)

    def test_kill_reports_group_and_host_effect_separately(self):
        samples = self.before + [reading(5.125, 'after', 160, 2, 3940, populated=0),
                                 reading(5.25, 'after', 160, 1, 4080, populated=0)]
        result = summarize('kill', samples, 5)
        self.assertEqual(result['effect_first_observed_s'], 0.125)
        self.assertEqual(result['eviction_host_half_return_first_observed_s'], 0.25)
        self.assertEqual(result['final_delta']['mem_available_bytes'], 144 * MIB)

    def test_freeze_measures_ack_even_if_memory_stays_charged(self):
        result = summarize('freeze', self.before + [reading(5.125, 'after', 160, 163, 3936, frozen=1)], 5)
        self.assertEqual(result['effect_first_observed_s'], 0.125)
        self.assertEqual(result['final_delta']['memory_current_bytes'], 0)
        self.assertEqual(result['after_rate_bytes_s'], 0)
