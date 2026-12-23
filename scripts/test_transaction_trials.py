"""Acceptance boundaries for paired Work Queue performance trials."""

import unittest

import transaction_trials as trials


class QueueTrials(unittest.TestCase):
    def test_cold_read_and_tail_outliers_are_separate_from_nearest_rank_p99(self):
        data = dict(
            items=32,
            completed=4,
            dispatch_us=500_000,
            elapsed_us=2_000_000,
            observer_first_us=5000,
            observer_us=[900, 400, 300] + [1] * 197,
        )
        result = trials.summarize(data)
        self.assertEqual(result["items_per_second"], 2)
        self.assertEqual(result["p99_us"], 300)
        self.assertEqual(result["max_us"], 900)
        data["observer_us"].pop()
        with self.assertRaisesRegex(ValueError, "warm samples"):
            trials.summarize(data)

    def test_ratios_keep_the_neighbouring_builds_paired(self):
        def pair(base, candidate):
            return {
                "base": {"items_per_second": base, "p99_us": base},
                "candidate": {"items_per_second": candidate, "p99_us": candidate},
            }

        # Both distributions have the same median, but the candidate
        # is slower in three of the five matched comparisons.
        pairs = [pair(2, 1), pair(4, 2), pair(8, 4), pair(1, 8), pair(3, 3)]
        result = trials.compare(pairs)
        self.assertFalse(result["passed"])
        self.assertEqual(result["median_ratios"]["items_per_second"], 0.5)
        with self.assertRaises(ValueError):
            trials.compare(pairs[:-1])

    def test_both_limits_are_inclusive_and_neither_can_mask_the_other(self):
        pair = {
            "base": {"items_per_second": 100, "p99_us": 100},
            "candidate": {"items_per_second": 95, "p99_us": 110},
        }
        self.assertTrue(trials.compare([pair] * 5)["passed"])
        pair["candidate"]["p99_us"] = 111
        self.assertFalse(trials.compare([pair] * 5)["passed"])
        pair["candidate"].update(items_per_second=94, p99_us=100)
        self.assertFalse(trials.compare([pair] * 5)["passed"])


if __name__ == "__main__":
    unittest.main()
