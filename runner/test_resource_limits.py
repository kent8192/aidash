import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from probe import PROTOCOL, simultaneous_children


class ResourceLimitsTest(unittest.TestCase):
    def test_capacity_probe_counts_only_children_alive_together(self):
        # Blocked children all count, and every one is reaped afterwards.
        self.assertEqual(simultaneous_children(4), 4)
        # A child that exited during a slow spawn loop never passes sequential
        # creation off as simultaneous capacity.
        children = [SimpleNamespace(poll=lambda exited=index == 0: 0 if exited else None,
                                    terminate=lambda: None, wait=lambda: 0) for index in range(4)]
        with patch('probe.subprocess.Popen', side_effect=children):
            self.assertEqual(simultaneous_children(4), 3)

    def test_probe_emits_the_protocol_the_runner_requires(self):
        admission = Path(__file__).parent / 'crates/aidash-runner/src/admission.rs'
        self.assertIn(f'report["protocol"] == "{PROTOCOL}"', admission.read_text())
