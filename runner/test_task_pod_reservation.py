"""Reservation policy tables: start small, follow use, keep the capacity ceiling."""

import unittest

from task_pod_reservation import (
    ReservationSamples,
    cpu_millis,
    cpu_quantity,
    decide,
    resolve,
)

MiB = 1 << 20
GiB = 1 << 30


def rows(samples, memory, millicores, seconds, step=10, start=0):
    """Append samples for a constant memory use and CPU rate."""
    usage = 0
    for index in range(seconds // step + 1):
        samples.add(start + index * step, memory, usage)
        usage += millicores * 1000 * step
    return samples


class ResolveTest(unittest.TestCase):
    def test_built_in_defaults_when_the_server_omits_the_field(self):
        self.assertEqual(
            resolve({}, 2000, 2 * GiB),
            {'start_cpu_millis': 250, 'floor_cpu_millis': 100,
             'start_memory_bytes': 512 * MiB, 'floor_memory_bytes': 256 * MiB},
        )

    def test_defaults_clamp_into_a_smaller_capacity(self):
        self.assertEqual(
            resolve({}, 100, 300 * MiB),
            {'start_cpu_millis': 100, 'floor_cpu_millis': 100,
             'start_memory_bytes': 300 * MiB, 'floor_memory_bytes': 256 * MiB},
        )

    def test_explicit_values_must_bracket_the_capacity(self):
        settings = {'task_reservation': {'start_cpu_millis': 300, 'floor_cpu_millis': 150,
                                         'start_memory_bytes': 768 * MiB,
                                         'floor_memory_bytes': 300 * MiB}}
        self.assertEqual(resolve(settings, 2000, 2 * GiB), settings['task_reservation'])
        for bad in (
            dict(settings['task_reservation'], floor_cpu_millis=400),
            dict(settings['task_reservation'], start_cpu_millis=3000),
            dict(settings['task_reservation'], floor_memory_bytes=1024 * MiB),
            dict(settings['task_reservation'], start_memory_bytes=3 * GiB),
            {key: value for key, value in settings['task_reservation'].items() if key != 'floor_cpu_millis'},
            dict(settings['task_reservation'], start_cpu_millis='300'),
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                resolve({'task_reservation': bad}, 2000, 2 * GiB)


class QuantityTest(unittest.TestCase):
    def test_cpu_quantities_round_trip(self):
        for millis, value in ((250, '250m'), (1000, '1'), (750, '750m'), (1500, '1500m')):
            self.assertEqual(cpu_quantity(millis), value)
            self.assertEqual(cpu_millis(value), millis)
        self.assertEqual(cpu_millis('0.5'), 500)
        for bad in ('', 'abc', '0', '-1', '1.5m'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                cpu_millis(bad)


class SamplesTest(unittest.TestCase):
    def test_memory_peak_and_cpu_average_come_from_the_window(self):
        samples = ReservationSamples()
        samples.add(0, 100 * MiB, 0)
        samples.add(10, 700 * MiB, 5_000_000)      # 500m over 10 s
        samples.add(70, 700 * MiB, 35_000_000)     # 500m over the next 60 s
        self.assertEqual(samples.memory_peak(70), 700 * MiB)
        self.assertAlmostEqual(samples.cpu_millicores(70), 500.0, places=6)
        self.assertAlmostEqual(samples.cpu_peak_millicores(70), 500.0, places=6)
        self.assertEqual(samples.span(70), 70)
        self.assertEqual(samples.latest_memory(), 700 * MiB)

    def test_cpu_peak_keeps_the_full_minute_ending_at_the_window_boundary(self):
        samples = ReservationSamples()
        for t in range(0, 661, 10):
            samples.add(t, 700 * MiB if t < 60 else 1, min(t, 60) * 500_000)
        self.assertEqual(samples.cpu_peak_millicores(660), 500)
        self.assertEqual(samples.memory_peak(660), 1)
        self.assertEqual(samples.span(660), 600)

    def test_a_counter_reset_is_not_a_negative_rate(self):
        samples = ReservationSamples()
        samples.add(0, 1, 10_000_000)
        samples.add(10, 1, 0)
        self.assertIsNone(samples.cpu_millicores(10))

    def test_old_rows_fall_out_of_the_window(self):
        samples = ReservationSamples()
        rows(samples, 100 * MiB, 100, 1200, step=60, start=0)
        self.assertEqual(samples.span(1200), 600)
        self.assertEqual(len(samples.rows), 11)


class DecideTest(unittest.TestCase):
    def setUp(self):
        self.capacity = {'capacity_cpu_millis': 1000, 'capacity_memory_bytes': 2 * GiB,
                         'floor_cpu_millis': 100, 'floor_memory_bytes': 256 * MiB}

    def test_no_change_when_the_pod_fits(self):
        samples = rows(ReservationSamples(), 300 * MiB, 150, 1200, step=10)
        self.assertIsNone(decide(
            current_cpu_millis=250, current_memory_bytes=512 * MiB, samples=samples,
            now=1200, **self.capacity))

    def test_memory_grows_at_eighty_percent_and_rounds_to_128_mib(self):
        samples = rows(ReservationSamples(), 450 * MiB, 10, 60, step=10)
        target = decide(current_cpu_millis=100, current_memory_bytes=512 * MiB,
                        samples=samples, now=60, **self.capacity)
        self.assertEqual(target['memory_bytes'], 768 * MiB)
        self.assertEqual(target['cpu_millis'], 100)
        self.assertTrue(target['grew'])
        self.assertFalse(target['shrank'])

    def test_memory_growth_stops_at_the_capacity(self):
        samples = rows(ReservationSamples(), 2 * GiB, 10, 60, step=10)
        self.assertIsNone(decide(
            current_cpu_millis=100, current_memory_bytes=2 * GiB,
            samples=samples, now=60, **self.capacity))

    def test_a_ten_second_burst_does_not_count_as_a_minute(self):
        samples = ReservationSamples()
        samples.add(0, 1, 0)
        for t in range(10, 61, 10):
            samples.add(t, 1, 8_000_000)
            self.assertIsNone(decide(current_cpu_millis=250, current_memory_bytes=512 * MiB,
                                     samples=samples, now=t, **self.capacity))
        self.assertAlmostEqual(samples.cpu_peak_millicores(60), 8000 / 60)
        samples.add(70.2, 1, 20_000_000)
        self.assertAlmostEqual(samples.cpu_millicores(70.2), 12000 / 60)

    def test_delayed_samples_interpolate_the_full_busy_minute(self):
        samples = rows(ReservationSamples(), 300 * MiB, 0, 480)
        for step in range(1, 10):
            t = 480 + 13.5 * step
            samples.add(t, 300 * MiB, int(max(0, t - 534) * 900_000))
        target = decide(current_cpu_millis=250, current_memory_bytes=512 * MiB,
                        samples=samples, now=601.5, **self.capacity)
        self.assertEqual(target['cpu_millis'], 1000)
        self.assertAlmostEqual(samples.cpu_millicores(601.5), 900)

    def test_missing_samples_or_a_counter_reset_cannot_shrink_a_busy_pod(self):
        for gap in (30, 95):
            samples = rows(ReservationSamples(), 300 * MiB, 0, 600 - gap)
            samples.add(600, 300 * MiB, 1_000_000)
            self.assertIsNone(decide(current_cpu_millis=250, current_memory_bytes=512 * MiB,
                                     samples=samples, now=600, **self.capacity))
        samples = rows(ReservationSamples(), 300 * MiB, 10, 590)
        samples.add(600, 300 * MiB, 0)
        self.assertIsNone(decide(current_cpu_millis=250, current_memory_bytes=512 * MiB,
                                 samples=samples, now=600, **self.capacity))

    def test_cpu_grows_on_the_minute_average_in_fifty_millicore_steps(self):
        samples = rows(ReservationSamples(), 100 * MiB, 220, 60, step=10)
        target = decide(current_cpu_millis=250, current_memory_bytes=512 * MiB,
                        samples=samples, now=60, **self.capacity)
        self.assertEqual(target['cpu_millis'], 350)

    def test_memory_shrinks_from_the_ten_minute_peak(self):
        samples = rows(ReservationSamples(), 800 * MiB, 10, 600, step=10)
        target = decide(current_cpu_millis=100, current_memory_bytes=2 * GiB,
                        samples=samples, now=600, **self.capacity)
        self.assertEqual(target['memory_bytes'], 1024 * MiB)
        self.assertTrue(target['shrank'])

    def test_memory_shrink_stops_at_the_floor(self):
        samples = rows(ReservationSamples(), 100 * MiB, 10, 600, step=10)
        target = decide(current_cpu_millis=100, current_memory_bytes=2 * GiB,
                        samples=samples, now=600, **self.capacity)
        self.assertEqual(target['memory_bytes'], 256 * MiB)

    def test_a_jittered_ten_second_window_still_counts_as_full(self):
        import random

        generator = random.Random(7)
        samples = ReservationSamples()
        moment, usage = 0.0, 0
        while moment < 1500:
            samples.add(moment, 100 * MiB, usage)
            step = 10 + generator.uniform(-1.5, 1.5)
            moment += step
            usage += int(10 * 1000 * step)
        # The pruned window spans 590-600 s with jittered sampling, never exactly 600.
        self.assertLess(samples.span(moment), 600)
        target = decide(current_cpu_millis=100, current_memory_bytes=2 * GiB,
                        samples=samples, now=moment, **self.capacity)
        self.assertEqual(target['memory_bytes'], 256 * MiB)
        self.assertTrue(target['shrank'])

    def test_no_shrink_before_a_full_window(self):
        samples = rows(ReservationSamples(), 100 * MiB, 10, 500, step=10)
        self.assertIsNone(decide(
            current_cpu_millis=100, current_memory_bytes=2 * GiB,
            samples=samples, now=500, **self.capacity))

    def test_no_shrink_within_ten_minutes_of_the_last_shrink(self):
        samples = rows(ReservationSamples(), 100 * MiB, 10, 1200, step=10)
        self.assertIsNone(decide(
            current_cpu_millis=100, current_memory_bytes=2 * GiB,
            samples=samples, now=1200, last_shrink_at=900, **self.capacity))
        target = decide(
            current_cpu_millis=100, current_memory_bytes=2 * GiB,
            samples=samples, now=1200, last_shrink_at=600, **self.capacity)
        self.assertEqual(target['memory_bytes'], 256 * MiB)

    def test_cpu_shrinks_on_the_ten_minute_peak_in_fifty_millicore_steps(self):
        samples = rows(ReservationSamples(), 100 * MiB, 300, 600, step=10)
        target = decide(current_cpu_millis=1000, current_memory_bytes=512 * MiB,
                        samples=samples, now=600, **self.capacity)
        self.assertEqual(target['cpu_millis'], 400)

    def test_a_memory_grow_and_a_cpu_shrink_share_one_decision(self):
        samples = rows(ReservationSamples(), 600 * MiB, 100, 600, step=10)
        target = decide(current_cpu_millis=1000, current_memory_bytes=512 * MiB,
                        samples=samples, now=600, **self.capacity)
        # 600 MiB is above 80 % of 512 MiB and shrinks CPU from its 100m peak.
        self.assertEqual(target['memory_bytes'], 1024 * MiB)
        self.assertEqual(target['cpu_millis'], 150)

    def test_reservation_outside_the_capacity_or_floor_is_rejected(self):
        samples = rows(ReservationSamples(), 100 * MiB, 10, 600, step=10)
        for current_cpu, current_memory in ((2000, 512 * MiB), (250, 3 * GiB), (50, 512 * MiB)):
            with self.subTest(cpu=current_cpu, memory=current_memory), self.assertRaises(ValueError):
                decide(current_cpu_millis=current_cpu, current_memory_bytes=current_memory,
                       samples=samples, now=600, **self.capacity)


if __name__ == '__main__':
    unittest.main()
