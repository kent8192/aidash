"""Policy checks for the matched Run message summary replay."""

import io
import json
import unittest
from pathlib import Path
from unittest.mock import patch

from projection_summary_replay import ARMS, STEPS, replay, report


def samples():
    return [
        {
            "arm": arm,
            "step": step,
            "repeat": repeat,
            "update": step in (1, 2),
            "compact": step == 4,
            "gap": 3 if step == 2 else 1,
            "input": 1000 if step == 1 else 100,
            "read": {"head": 10, "tail": 50, "append": 80}[arm],
            "seconds": 1,
            "correct": True,
            "model": "model",
            "provider": "provider",
            "matched": True,
        }
        for arm in ARMS
        for repeat in range(3)
        for step in range(STEPS)
    ]


class SummaryReplayTest(unittest.TestCase):
    def test_weighted_hits_and_any_wrong_answer_veto_a_faster_candidate(self):
        rows = samples()
        rows[-1]["correct"] = False
        result = report(rows)
        self.assertEqual(result["winner"], "tail")
        self.assertAlmostEqual(result["tail"]["groups"]["update"]["hit"], 100 / 1100)
        self.assertEqual(result["tail"]["groups"]["update_long"]["measured"], 3)
        self.assertEqual(result["append"]["overall"]["incorrect"], 1)

    def test_missing_read_and_unmatched_start_remain_distinguishable(self):
        rows = samples()
        rows[-1].update(matched=False, input=None, read=None)
        rows[STEPS * 3 + 1]["read"] = None
        result = report(rows)
        self.assertIsNone(result["winner"])
        self.assertEqual(result["append"]["overall"]["unmatched"], 1)
        self.assertEqual(result["tail"]["groups"]["update"]["measured"], 5)
        self.assertEqual(result["tail"]["overall"]["unmatched"], 0)

    def test_slowdown_extra_uncached_input_and_different_routes_fail_closed(self):
        for change in ({"seconds": 1.11}, {"input": 2000}, {"provider": "other"}, {"read": 10}):
            with self.subTest(change=change):
                rows = samples()
                for row in rows:
                    if row["arm"] != "head":
                        row.update(change)
                self.assertIsNone(report(rows)["winner"])

    def test_comparison_needs_identical_complete_schedules(self):
        for change in ({"step": 4}, {"compact": True}, {"read": None}):
            with self.subTest(change=change):
                rows = samples()
                rows[-1].update(change)
                self.assertIsNone(report(rows)["winner"])

    def test_provider_error_without_a_completion_stops_the_paid_replay(self):
        first = {
            "arm": "head",
            "step": 0,
            "update": True,
            "compact": False,
            "body": {"messages": [{"content": "fixture"}]},
            "system": "fixture",
        }
        stream = io.StringIO()
        with patch("projection_summary_replay.dispatch", return_value={"error": {"code": 429}}):
            rows = replay({("head", 0): first}, stream, True, None)
        self.assertEqual(report(rows)["head"]["overall"]["unmatched"], 1)
        self.assertIsNone(report(rows)["head"]["overall"]["read"])
        self.assertFalse(json.loads(stream.getvalue())["matched"])

    def test_recorded_provider_counters_are_reproducible(self):
        path = (
            Path(__file__).resolve().parents[1]
            / "docs/evaluation/native-run-message-summary-2026-12-13.jsonl"
        )
        result = report([json.loads(line) for line in path.read_text().splitlines()])
        self.assertEqual(result["winner"], "tail")
        for arm, read, total, incorrect in [
            ("head", 3256, 84782, 8),
            ("tail", 52616, 86282, 0),
            ("append", 61052, 87033, 4),
        ]:
            update = result[arm]["groups"]["update"]
            self.assertEqual((update["read"], update["input"]), (read, total))
            self.assertEqual(result[arm]["overall"]["incorrect"], incorrect)
