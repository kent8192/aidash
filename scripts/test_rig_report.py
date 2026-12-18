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
