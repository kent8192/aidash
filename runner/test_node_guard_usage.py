"""The node guard exposes the Pod cgroup the reservation controller reads (D3)."""

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import node_guard

UID = '0a7d80b4-a97f-4f39-8d91-4b54bbd5d36b'
CONTAINER = 'cri-containerd-' + 'a' * 64 + '.scope'


class PodUsageTest(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)
        escaped = UID.replace('-', '_')
        self.pod = (self.root / 'kubelet.slice/kubelet-kubepods.slice/kubelet-kubepods-burstable.slice'
                    / f'kubelet-kubepods-burstable-pod{escaped}.slice')
        self.container = self.pod / CONTAINER
        self.container.mkdir(parents=True)
        (self.pod / 'memory.current').write_text('12345678')
        (self.pod / 'memory.peak').write_text('23456789')
        (self.pod / 'memory.max').write_text(str(2 << 30))
        (self.pod / 'cpu.stat').write_text('usage_usec 987654\nuser_usec 1\nsystem_usec 2\n')

    def usage(self):
        with patch.object(node_guard, 'CGROUP_ROOT', self.root):
            return node_guard.read_pod_usage(self.container, UID)

    def test_reads_the_pod_level_ancestor_of_the_sentry_cgroup(self):
        usage = self.usage()
        self.assertEqual(usage['memory_current_bytes'], 12345678)
        self.assertEqual(usage['memory_peak_bytes'], 23456789)
        self.assertEqual(usage['memory_limit_bytes'], 2 << 30)
        self.assertEqual(usage['cpu_usage_usec'], 987654)
        self.assertIsInstance(usage['sampled_at'], float)

    def test_an_unlimited_memory_ceiling_is_reported_as_none(self):
        (self.pod / 'memory.max').write_text('max')
        self.assertIsNone(self.usage()['memory_limit_bytes'])

    def test_a_missing_memory_peak_falls_back_to_the_current_value(self):
        (self.pod / 'memory.peak').unlink()
        self.assertEqual(self.usage()['memory_peak_bytes'], 12345678)

    def test_another_pods_cgroup_is_not_used(self):
        with patch.object(node_guard, 'CGROUP_ROOT', self.root), self.assertRaisesRegex(
                ValueError, 'pod cgroup not found'):
            node_guard.read_pod_usage(self.container, '11111111-2222-3333-4444-555555555555')

    def test_missing_cpu_accounting_is_refused(self):
        (self.pod / 'cpu.stat').write_text('user_usec 1\n')
        with patch.object(node_guard, 'CGROUP_ROOT', self.root), self.assertRaisesRegex(
                ValueError, 'usage unavailable'):
            node_guard.read_pod_usage(self.container, UID)

    def test_a_cgroupfs_pod_directory_keeps_the_dashes(self):
        cgroupfs = self.root / 'kubepods/burstable' / ('pod' + UID)
        container = cgroupfs / ('a' * 64)
        container.mkdir(parents=True)
        with patch.object(node_guard, 'CGROUP_ROOT', self.root):
            self.assertEqual(node_guard.pod_cgroup(container, UID), cgroupfs)

    def test_the_systemd_pod_slice_is_found(self):
        with patch.object(node_guard, 'CGROUP_ROOT', self.root):
            self.assertEqual(node_guard.pod_cgroup(self.container, UID), self.pod)

    def test_paths_outside_the_cgroup_root_are_never_searched(self):
        outside = self.root.parent / ('pod' + UID.replace('-', '_') + '.slice')
        with patch.object(node_guard, 'CGROUP_ROOT', self.root), self.assertRaisesRegex(
                ValueError, 'pod cgroup not found'):
            node_guard.pod_cgroup(outside, UID)


if __name__ == '__main__':
    unittest.main()
