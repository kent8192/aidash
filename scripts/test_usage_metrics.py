#!/usr/bin/env python3
import unittest

from usage_metrics import prefix_metrics, settled_attempts


class PrefixMetricsTest(unittest.TestCase):
    def test_previous_input_pairs_use_the_whole_predecessor_and_cap_each_read(self):
        first = dict(input_tokens=20_000, cache_read_tokens=0, output_tokens=999,
                     cache_diagnostic={"cause": "initial"})
        after = dict(input_tokens=25_000, cache_read_tokens=19_997, cache_diagnostic={
            "previous": "first", "previous_input_tokens": 20_000, "cause": "new_input",
            "eligible_tokens": 20_000, "required_bytes": 42, "preserved_bytes": 42})
        folded = dict(input_tokens=30_000, cache_read_tokens=29_000, cache_diagnostic={
            "previous": "after", "previous_input_tokens": 25_000, "cause": "compaction",
            "eligible_tokens": 8_000, "reused_tokens": 7_000})
        blocked = dict(outcome="rejected", rejection_class="not_dispatched")
        result = prefix_metrics([first, after, blocked, folded])
        pair = result["previous_input"]
        self.assertEqual((pair["numerator"], pair["denominator"]), (44_997, 45_000))
        self.assertEqual(pair["verdict"], "pass")
        self.assertEqual(result["hit"]["denominator"], 75_000)
        self.assertIsNone(result["reuse"]["rate"])
        self.assertEqual(prefix_metrics([after])["previous_input"]["verdict"], "miss")

    def test_previous_input_rejects_unlinked_counts_and_preserves_missing_reads(self):
        linked = dict(input_tokens=11_000, cache_read_tokens=9_999, cache_diagnostic={
            "previous": "a", "previous_input_tokens": 10_000, "cause": "new_input"})
        def measured(records):
            return prefix_metrics(records)["previous_input"]
        self.assertEqual(measured([linked])["verdict"], "pass")
        missing = measured([linked, dict(linked, cache_read_tokens=None)])
        self.assertEqual(missing["lower_bound"], 9_999 / 20_000)
        self.assertEqual(missing["verdict"], "insufficient")
        shorter = measured([dict(linked, input_tokens=4_000, cache_read_tokens=None)])
        self.assertIsNone(shorter["rate"])
        self.assertEqual(shorter["upper_bound"], 0.4)
        self.assertEqual(shorter["verdict"], "miss")
        for extra in ({}, {"cache_diagnostic": {"previous": "b", "eligible_upper_bound": 10}},
                      {"cache_diagnostic": {"previous_input_tokens": 10}},
                      dict(linked, cache_read_tokens=0)):
            with self.subTest(extra=extra):
                self.assertNotEqual(measured([linked, extra])["verdict"], "pass")
        with self.assertRaises(ValueError):
            measured([dict(linked, input_tokens=10)])
        with self.assertRaises(ValueError):
            measured([dict(linked, cache_diagnostic={"previous": "a", "previous_input_tokens": True})])

    def test_an_attempt_counts_once_and_an_unknown_state_accepts_no_late_response(self):
        start = {"attempt_id": "attempt1", "purpose": "main", "outcome": "dispatched"}
        first = dict(start, outcome="completed", input_tokens=1000, cache_read_tokens=0)
        retry = dict(first, attempt_id="attempt2", cache_read_tokens=1000, cache_diagnostic={
            "violation": True, "required_bytes": 1024, "preserved_bytes": None})
        attempts = settled_attempts([start, first, first, retry])
        self.assertEqual(attempts, [first, retry])
        self.assertEqual(prefix_metrics(attempts)["hit"]["rate"], 0.5)
        self.assertEqual(prefix_metrics(attempts)["preservation"]["verdict"], "miss")
        with self.assertRaises(ValueError):
            settled_attempts([dict(start, outcome="unknown"), first])
        with self.assertRaises(ValueError):
            prefix_metrics([dict(first, cache_read_tokens=1001)])
        self.assertIsNone(settled_attempts(None))

    def test_unattributed_reads_still_limit_reuse(self):
        partial = {"purpose": "main", "input_tokens": 21000, "cache_read_tokens": 6000,
                   "cache_diagnostic": {"cause": "new_input", "required_bytes": 40000,
                                        "preserved_bytes": 40000, "eligible_tokens": 20000}}
        rates = prefix_metrics([partial])
        reuse = rates["reuse"]
        self.assertIsNone(reuse["rate"])
        self.assertEqual(reuse["unknown"], 1)
        self.assertEqual(reuse["lower_bound"], 0)
        self.assertEqual(reuse["upper_bound"], 0.3)
        self.assertEqual(reuse["verdict"], "miss")
        self.assertEqual(rates["preservation"]["verdict"], "pass")
        known = {"purpose": "main", "input_tokens": 5000, "cache_read_tokens": 5000,
                 "cache_diagnostic": {"eligible_tokens": 5000, "reused_tokens": 5000}}
        pooled = prefix_metrics([partial, known])["reuse"]
        self.assertEqual(pooled["lower_bound"], 5000 / 25000)
        self.assertEqual(pooled["upper_bound"], 11000 / 25000)
        self.assertEqual(pooled["verdict"], "miss")
        # With only an upper limit on eligibility, the optimistic outcome
        # includes exactly the 6,000 observed reads and no other new input.
        partial["cache_diagnostic"] = {"eligible_upper_bound": 20000}
        known["cache_diagnostic"]["eligible_tokens"] = 10000
        pooled = prefix_metrics([partial, known])["reuse"]
        self.assertEqual(pooled["lower_bound"], 5000 / 30000)
        self.assertEqual(pooled["upper_bound"], 11000 / 16000)

    def test_cache_metrics_distinguish_preservation_and_reuse(self):
        attempt = {"purpose": "main", "input_tokens": 21000, "cache_read_tokens": 6000,
                   "cache_diagnostic": {"required_bytes": 80000, "preserved_bytes": 80000,
                                        "eligible_tokens": 20000, "reused_tokens": 6000}}
        rates = prefix_metrics([attempt])
        self.assertEqual(rates.get("preservation", {}).get("rate"), 1)
        self.assertAlmostEqual(rates["reuse"]["rate"], .30)
        self.assertEqual(rates["reuse"]["verdict"], "miss")
        # A justified rebase removes only its affected tokens. A spurious
        # rewrite does not shrink the denominator to the bytes that matched.
        attempt["cache_diagnostic"].update(eligible_tokens=12000, required_bytes=48000, preserved_bytes=24000)
        rates = prefix_metrics([attempt])
        self.assertEqual(rates["reuse"]["rate"], .5)
        self.assertEqual(rates["preservation"]["verdict"], "miss")
        self.assertAlmostEqual(rates["hit"]["rate"], 6000 / 21000)
        del attempt["cache_diagnostic"]["reused_tokens"]
        self.assertIsNone(prefix_metrics([attempt])["reuse"]["rate"])

    def test_cache_metrics_withhold_unproven_passes(self):
        first = {"attempt_id": "a", "purpose": "main", "input_tokens": 100000, "cache_read_tokens": 95000}
        missing = {"attempt_id": "b", "purpose": "auxiliary", "outcome": "unknown", "estimated_tokens": 5}
        self.assertEqual(prefix_metrics([first]).get("hit", {}).get("verdict"), "pass")
        # A snapshot cannot prove more eligible reads than the Usage Record.
        for reported in (3, None):
            with self.subTest(reported=reported):
                attempt = dict(first, cache_read_tokens=reported,
                               cache_diagnostic={"eligible_tokens": 100, "reused_tokens": 100})
                self.assertEqual(prefix_metrics([attempt])["reuse"]["verdict"], "insufficient")
        def hit():
            return prefix_metrics([first, missing])["hit"]
        self.assertIsNone(hit()["lower_bound"])
        self.assertIsNone(hit()["upper_bound"])
        self.assertEqual(hit()["verdict"], "insufficient")
        missing["cache_diagnostic"] = {"input_upper_bound": 1000}
        self.assertAlmostEqual(hit()["lower_bound"], 95000 / 101000)
        self.assertAlmostEqual(hit()["upper_bound"], 96000 / 101000)
        self.assertIsNone(hit()["rate"])
        self.assertEqual(hit()["verdict"], "insufficient")
        first["cache_read_tokens"] = 96000
        self.assertEqual(hit()["verdict"], "pass")
        missing["input_tokens"] = 1000
        missing["cache_read_tokens"] = 0
        self.assertAlmostEqual(hit()["rate"], 96000 / 101000)
        missing["cache_diagnostic"]["pre_dispatch_rejection"] = True
        missing.update(outcome="rejected", input_tokens=None, cache_read_tokens=None)
        self.assertEqual(hit()["rate"], .96)
        # A contradictory witness proves neither local rejection nor
        # the proposed upper bound on this provider request.
        missing.update(rejection_class="provider_rejected")
        self.assertIsNone(hit()["lower_bound"])
        self.assertEqual(hit()["verdict"], "insufficient")
        # Only the explicit local class is proof when no diagnostic survived.
        del missing["cache_diagnostic"]
        missing.update(rejection_class="not_dispatched")
        self.assertEqual(hit()["rate"], .96)
        missing.update(rejection_class="provider_rejected")
        self.assertIsNone(hit()["rate"])
        empty = prefix_metrics([])
        self.assertTrue(all(r["verdict"] == "insufficient" for r in empty.values()))


if __name__ == "__main__":
    unittest.main()
