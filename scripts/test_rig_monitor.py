from contextlib import closing
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from uuid import uuid4

from rig_monitor import observe


class Monitor(unittest.TestCase):
    def test_interruptions_and_exclusive_resume(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name)
        root = uuid4()
        (home / "submitted").touch()
        (home / "opened.json").write_text(json.dumps({"id": str(root)}))
        jobs = {}
        for role in ("supervisor", "server", "worker"):
            child = subprocess.Popen(["sleep", "60"])
            self.addCleanup(child.wait)
            self.addCleanup(child.terminate)
            jobs[role] = child
        pids = {role: child.pid for role, child in jobs.items()}
        expected = dict.fromkeys(pids, "present")
        with closing(observe(home, root, pids, 0)) as monitor:
            self.assertEqual(next(monitor)["processes"], expected)
            with self.assertRaises(BlockingIOError):
                next(observe(home, root, pids, 0))
            for role, child in jobs.items():
                child.terminate()
                child.wait()
                expected[role] = "missing"
                self.assertEqual(next(monitor)["processes"], expected)
        with self.assertRaisesRegex(ValueError, "root mismatch"):
            next(observe(home, uuid4(), pids, 0))
        with closing(observe(home, root, pids, 0)) as resumed:
            self.assertEqual(next(resumed)["root"], str(root))
            (home / "STOP").touch()
            self.assertEqual(list(resumed), [])

    def test_observation_recovers_from_initial_probe_failure_and_ignores_other_roots(self):
        from unittest.mock import patch
        import time

        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            root = uuid4()
            (home / "submitted").touch()
            (home / "opened.json").write_text(json.dumps({"id": str(root)}))
            samples = home / "samples.jsonl"

            def sample(task, runs):
                with samples.open("a") as log:
                    print(json.dumps({"epoch": time.time(), "counts": {
                        "root": str(task), "runs": [{"n": runs}]}}), file=log)

            sample(uuid4(), 11)
            with patch("rig_monitor.identity", side_effect=[
                subprocess.TimeoutExpired("ps", 5), "original", None, "replacement"
            ]), closing(observe(home, root, {"supervisor": 10}, 0)) as monitor:
                first = next(monitor)
                self.assertEqual(first["processes"]["supervisor"], "unknown")
                self.assertIsNone(first["runs"])
                sample(root, 4)
                second = next(monitor)
                self.assertEqual(second["processes"]["supervisor"], "present")
                self.assertEqual(second["runs"], 4)
                self.assertEqual(next(monitor)["processes"]["supervisor"], "missing")
                self.assertEqual(next(monitor)["processes"]["supervisor"], "replaced")
            with closing(observe(home, root, {}, 0)) as resumed:
                self.assertEqual(next(resumed)["runs"], 4)
