"""The rig refuses work unless its node storage verifies now (#1832)."""
import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

SPEC = importlib.util.spec_from_file_location(
    'check_rig', Path(__file__).with_name('check-rig-scratch-storage.py'))
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)


class FakeCluster:
    """kubectl and docker as a node with working, missing or stuck storage."""

    def __init__(self, status=None, bind=True, release=True, log='verified'):
        self.status = status or {'state': 'verified', 'boot_id': 'boot-1'}
        self.bind, self.release, self.log = bind, release, log
        self.calls = []
        self.now = 0.0
        self.deleted = False

    def reply(self, value=None, code=0):
        text = value if isinstance(value, str) else json.dumps(value)
        return SimpleNamespace(returncode=code, stdout=text if code == 0 else '', stderr='' if code == 0 else text)

    def run(self, command, input=None, **_kwargs):
        self.calls.append(command)
        if 'create' in command:
            self.created = json.loads(input)
        if command[:2] == ['docker', 'exec']:
            return self.reply(self.status if command[-1].endswith('.json') else 'boot-1\n')
        arguments = command[3:]
        if arguments[:1] == ['apply'] or 'create' in arguments:
            return self.reply('')
        if 'delete' in arguments:
            self.deleted = True
            return self.reply('')
        if 'logs' in arguments:
            return self.reply(self.log + '\n')
        if arguments[:2] == ['get', 'pv']:
            return self.reply('' if self.deleted and self.release else 'persistentvolume/pv-1\n')
        kind = arguments[arguments.index('get') + 1]
        if kind == 'pvc':
            return self.reply({'spec': {'volumeName': 'pv-1'} if self.bind else {}})
        return self.reply({'spec': {'nodeName': 'worker-2'}, 'status': {'phase': 'Succeeded'}})

    def rig(self, node='node-1'):
        def sleep(seconds):
            self.now += seconds
        return CHECK.Rig(['kubectl', '--kubeconfig', 'k'], ['docker'], node, 'scratch-class',
                         'helper@sha256:' + 'a' * 64, run=self.run, clock=lambda: self.now, sleep=sleep)


class CheckRigScratchStorageTest(unittest.TestCase):
    def health(self, verified=True, age=0):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        path = Path(folder.name) / 'health.json'
        path.write_text(json.dumps({'protocol': 'aidash-runner/3', 'verified': verified,
                                    'error': None if verified else 'Execution Pod admission failed'}))
        os.utime(path, (path.stat().st_mtime - age,) * 2)
        return path

    def test_a_working_node_passes_and_leaves_no_probe_behind(self):
        cluster = FakeCluster()
        CHECK.check(cluster.rig(), self.health())
        claim = cluster.created['items'][0]
        self.assertEqual(claim['spec']['storageClassName'], 'scratch-class')
        self.assertEqual(claim['spec']['resources']['requests']['storage'], str(1 << 30))
        self.assertTrue(cluster.deleted)

    def test_a_refused_node_is_reported_before_any_probe(self):
        cluster = FakeCluster(status={'state': 'refused', 'boot_id': 'boot-1',
                                      'reason': 'backing file /var/lib/more.img is missing'})
        with self.assertRaisesRegex(CHECK.Refused, 'more.img is missing'):
            CHECK.check(cluster.rig(), self.health())
        self.assertFalse(any('create' in call for call in cluster.calls))

    def test_a_status_from_an_earlier_boot_is_not_trusted(self):
        cluster = FakeCluster(status={'state': 'verified', 'boot_id': 'boot-0'})
        with self.assertRaisesRegex(CHECK.Refused, 'earlier boot'):
            CHECK.check(cluster.rig(), self.health())

    def test_an_unbound_claim_fails_after_120_seconds_and_is_deleted(self):
        cluster = FakeCluster(bind=False)
        with self.assertRaisesRegex(CHECK.Refused, 'within 120 s'):
            CHECK.check(cluster.rig(), self.health())
        self.assertGreaterEqual(cluster.now, 120)
        self.assertTrue(cluster.deleted)

    def test_a_failed_write_is_refused(self):
        cluster = FakeCluster(log='mismatch')
        with self.assertRaisesRegex(CHECK.Refused, '16 MiB write probe failed: mismatch'):
            CHECK.check(cluster.rig(), self.health())

    def test_a_volume_that_is_never_released_is_refused(self):
        cluster = FakeCluster(release=False)
        with self.assertRaisesRegex(CHECK.Refused, 'pv-1 was not released within 120 s'):
            CHECK.check(cluster.rig(), self.health())

    def test_the_runner_must_have_admitted_execution_pods_recently(self):
        with self.assertRaisesRegex(CHECK.Refused, 'has not admitted'):
            CHECK.check(FakeCluster().rig(), self.health(verified=False))
        cluster = FakeCluster()
        with self.assertRaisesRegex(CHECK.Refused, 'older than 120 s'):
            CHECK.check(cluster.rig(), self.health(age=600))
        self.assertFalse(any('create' in call for call in cluster.calls))

    def test_without_pinned_node_it_checks_the_node_from_pod_spec_node_name(self):
        cluster = FakeCluster()
        CHECK.check(cluster.rig(node=None), self.health())
        pod_manifest = cluster.created['items'][1]
        self.assertNotIn('nodeSelector', pod_manifest['spec'])
        docker_execs = [call for call in cluster.calls if call[:2] == ['docker', 'exec']]
        self.assertTrue(docker_execs)
        self.assertTrue(all(call[2] == 'worker-2' for call in docker_execs), docker_execs)


if __name__ == '__main__':
    unittest.main()
