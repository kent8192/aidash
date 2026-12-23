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
