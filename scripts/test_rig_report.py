import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from uuid import uuid4

from rig_report import count_events, summarize


class Reports(unittest.TestCase):
    def test_recovery_requires_new_counts_for_the_same_root(self):
        root = uuid4()
        counts = {"root": str(root), "runs": [{"n": 4}, {"n": 7}]}
        first = {"epoch": 1, "counts": counts}
        rows = [json.dumps(first)]

        def report(now=10):
            return summarize(rows, root, now, 30)

        self.assertEqual(report()["run_groups"], 2)
        self.assertEqual(report()["runs"], 11)
        self.assertIsNone(report(1786)["runs"])
        self.assertEqual(report(1786)["age_seconds"], 1785)
        rows.extend([json.dumps({"epoch": 3, "error": "consent"}), json.dumps(first),
                     json.dumps({"epoch": 5, "counts": dict(counts, root=str(uuid4()))})])
        self.assertIsNone(report()["runs"])
        rows.append(json.dumps(dict(first, epoch=7)))
        self.assertEqual(report()["runs"], 11)
        self.assertFalse(report()["collector_error"])
        rows.append('{"epoch":')
        self.assertIsNone(report()["runs"])
        self.assertEqual(report()["malformed_rows"], 1)

    def test_rotation_and_repeated_paths(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "worker.log"
            path.write_text("WARN failed\nINFO ready\n")
            previous = path.rename(path.with_suffix(".log.1"))
            path.write_text("ERROR failed\n")
            self.assertEqual(count_events([path, previous, previous]), 2)
            self.assertIsNone(count_events([]))

    def test_usage_is_scoped_to_latest_good_counts(self):
        root = uuid4()
        usage = [{"upstream_model": "reader", "purpose": "main", "outcome": "completed",
                  "n": 2, "inputs": 15, "hits": 10, "reported": 2},
                 {"upstream_model": "other", "purpose": "main", "outcome": "completed",
                  "n": 1, "inputs": 10, "hits": None, "reported": 0}]
        counts = {"root": str(root), "runs": None, "usage": usage}
        rows = [json.dumps({"epoch": 1, "counts": counts})]
        self.assertEqual(summarize(rows, root, 2, 5)["cache"], usage)
        self.assertIsNone(summarize(rows, root, 7, 5)["cache"])
        rows.extend([json.dumps({"epoch": 4, "error": "offline"}),
                     json.dumps({"epoch": 2, "counts": counts})])
        self.assertIsNone(summarize(rows, root, 5, 5)["cache"])

    def test_unreported_lists_are_unknown_and_empty_lists_are_zero(self):
        root = uuid4()
        for value, runs, cache in ((None, None, None), ([], 0, [])):
            counts = {"root": str(root), "runs": value, "usage": value}
            report = summarize([json.dumps({"epoch": 1, "counts": counts})], root, 2, 5)
            self.assertEqual((report["runs"], report["run_groups"], report["cache"]),
                             (runs, runs, cache))
            self.assertFalse(report["collector_error"])

    def test_replayed_rows_do_not_clear_a_later_failure(self):
        root = uuid4()

        def row(epoch, n):
            return json.dumps({"epoch": epoch, "counts": {"root": str(root), "runs": [{"n": n}]}})

        rows = [row(1, 4), row(5, -1), row(2, 4)]
        self.assertTrue(summarize(rows, root, 6, 30)["collector_error"])
        self.assertIsNone(summarize(rows, root, 6, 30)["runs"])
        self.assertEqual(summarize([*rows, row(6, 7)], root, 7, 30)["runs"], 7)
        rows = [row(5, 4), '{"epoch":', json.dumps({"epoch": 3, "error": "offline"})]
        self.assertTrue(summarize(rows, root, 6, 30)["collector_error"])

    def test_offsets_survive_restart_rename_truncation_and_split_lines(self):
        with TemporaryDirectory() as tmp:
            log = Path(tmp) / "server.log"
            offsets = Path(tmp) / "offsets.json"
            log.write_bytes(b"ERROR first\nWAR")
            self.assertEqual(count_events([log], offsets), 1)
            with log.open("ab") as stream:
                stream.write(b"N second\n")
            self.assertEqual(count_events([log], offsets), 2)
            previous = log.rename(log.with_suffix(".log.1"))
            log.write_bytes(b"ERROR third\n")
            self.assertEqual(count_events([log, previous], offsets), 3)
            self.assertEqual(count_events([previous, log], offsets), 3)
            log.write_bytes(b"INFO truncated file was rewritten\n")
            self.assertEqual(count_events([log, previous], offsets), 2)

    def test_malformed_usage_is_not_measured_zero(self):
        root = uuid4()
        for usage in ({}, "", False, 0):
            with self.subTest(usage=usage):
                counts = {"root": str(root), "runs": [], "usage": usage}
                row = json.dumps({"epoch": 1, "counts": counts})
                report = summarize([row], root, 2, 5)
                self.assertIsNone(report["cache"])
                self.assertTrue(report["collector_error"])
                self.assertEqual(report["malformed_rows"], 1)
