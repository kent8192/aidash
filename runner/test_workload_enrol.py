"""Worker shutdown during enrolment and certificate renewal."""

import signal
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import workload_enrol  # noqa: E402


class WorkerShutdown(unittest.TestCase):
    def setUp(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            self.addCleanup(signal.signal, sig, signal.getsignal(sig))
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name)
        token = self.path / 'token'
        token.write_text('test')
        trust = self.path / 'ca.pem'
        trust.write_text('root')
        self.config = {
            'material': directory.name,
            'identity': {'workload': 'worker'},
            'token_file': token,
            'trust': trust,
        }
        self.enterContext(patch.object(workload_enrol, 'new_request', return_value=b'csr'))

    def test_stopping_during_enrolment_never_starts_a_worker(self):
        def interrupted(*args):
            signal.raise_signal(signal.SIGTERM)
            return time.time() + 3600

        marker = self.path / 'started'
        with patch.object(workload_enrol, 'enrol', interrupted):
            result = workload_enrol.run(self.config, [
                sys.executable, '-c', 'import pathlib, sys; pathlib.Path(sys.argv[1]).touch()', str(marker)
            ])
        self.assertEqual(result, 0)
        self.assertFalse(marker.exists())

    def test_repeated_termination_waits_for_one_drain(self):
        # The child asks the supervisor to stop twice, like preStop followed by kubelet.
        child = """
import os, signal, sys, time
def drain(sig, frame):
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(2))
    os.kill(os.getppid(), signal.SIGTERM)
    time.sleep(0.2)
    sys.exit(0)
signal.signal(signal.SIGTERM, drain)
os.kill(os.getppid(), signal.SIGTERM)
time.sleep(3)
sys.exit(3)
"""
        with patch.object(workload_enrol, 'enrol', return_value=time.time() + 3600):
            result = workload_enrol.run(self.config, [sys.executable, '-c', child])
        self.assertEqual(result, 0)
