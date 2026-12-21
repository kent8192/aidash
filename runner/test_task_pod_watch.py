"""The stateless Runner side of the Task Layer machines (#1731, ADR 0217).

The Runner reports what Kubernetes shows and decides no transitions: a watch
cache of labelled Pods, claims and Nodes, the events it saw, and idempotent
commands that answer "gone" for an absent target.
"""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import time
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

from task_layer import EMPTY_MANIFEST
from task_pod_fixtures import FakeKube
from task_pod_watch import EMITTED, KINDS, LABEL_ADMISSION, POOL_READY, TaskPodWatch
from task_pods import TaskBackend, TaskPods, allocation_key

FIXTURE = Path(__file__).resolve().parent.parent / 'crates/aidash-domain/tests/fixtures/runner_observations.json'
NOW = 1_800_000_000


def binding(**changes):
    return dict(dict(
        pod_id=str(uuid4()), pod_generation=1, task_id=str(uuid4()), task_generation=1,
        layer_id=str(uuid4()), scratch_space_id=str(uuid4()), base_manifest=EMPTY_MANIFEST,
        manifest_bytes=2,
    ), **changes)


def lease():
    return int(time.time()) + 30


def node(name, uid=None, boot=None):
    return {'metadata': {'name': name, 'uid': uid or str(uuid4())},
            'status': {'nodeInfo': {'bootID': boot or str(uuid4())}}}


def sync(manager):
    """The watch's full list of every kind, as at start and every five minutes."""
    for kind in KINDS:
        manager.watch.sync(kind)
    return manager.observations(manager.watch.boot, 0)


class Cluster(TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.cluster = FakeKube(self.root)
        self.cluster.put('nodes', node('node-a'))

    def manager(self):
        manager = TaskPods(self.cluster)
        self.cluster.task_pods = manager
        self.stopped = []
        manager.controller = self.cluster.stopping_controller(self.stopped)
        return manager

    def send(self, manager, row, path, **body):
        return manager.request(row['task_id'], path, dict(body, placement=row, lease_expires_at=lease()),
                               self.cluster.ensure_dispatch())


class SharedFixtureTest(TestCase):
    """(b) Every observation the Runner emits has exactly the shared fixture's keys."""

    def test_every_emitted_observation_matches_the_shared_fixture(self):
        fixture = json.loads(FIXTURE.read_text())
        keys = {}
        for item in fixture:
            keys.setdefault(item['kind'], set(item))
        ids = dict(pod_id=str(uuid4()), task_layer_id=str(uuid4()), pod_generation=3, task_generation=2)
        samples = {
            'pod_gone': lambda make: [make(NOW, ids, str(uuid4()), reason)
                                      for reason in ('stopped', 'lost', 'oom', 'evicted')],
            'termination_confirmed': lambda make: [make(NOW, ids, str(uuid4()))],
            'volume_resized': lambda make: [make(NOW, ids['task_layer_id'], 2, 1 << 30),
                                            make(NOW, None, None, 1 << 30)],
            'node_gone': lambda make: [make(NOW, 'node-a')],
            'orphan_observed': lambda make: [make(NOW, 'pod', 'scratch-x'), make(NOW, 'volume', 'task-layer-x')],
        }
        self.assertEqual(set(samples), set(EMITTED))
        for kind, make in EMITTED.items():
            for observation in samples[kind](make):
                with self.subTest(kind=kind, observation=observation):
                    self.assertIn(observation['kind'], keys)
                    self.assertEqual(set(observation), keys[observation['kind']])
                    self.assertRegex(observation['observed_at'], r'^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$')
        with self.assertRaises(ValueError):
            EMITTED['pod_gone'](NOW, ids, 'uid', 'stopped_by_runner')

    def test_the_watch_emits_only_fixture_shaped_observations(self):
        fixture = json.loads(FIXTURE.read_text())
        keys = {item['kind']: set(item) for item in fixture}
        cluster = FakeKube(Path('/nonexistent'))
        watch = TaskPodWatch(cluster)
        row = binding()
        pod = cluster.pod(row)
        claim = cluster.claim(row)
        watch.replace('pods', [pod], NOW)
        watch.replace('volumes', [claim], NOW)
        watch.replace('nodes', [node('node-a', 'u1', 'b1')], NOW)
        watch.apply('pods', 'ADDED', dict(pod, metadata=dict(pod['metadata'], uid='orphan', name='orphan',
                                                             labels={'aidash.run/task-layer': row['layer_id']})))
        watch.apply('volumes', 'MODIFIED', dict(claim, status={'phase': 'Bound', 'capacity': {'storage': str(2 << 30)}}))
        watch.apply('nodes', 'MODIFIED', node('node-a', 'u1', 'b2'))
        watch.termination_confirmed(row, pod['metadata']['uid'], NOW)
        watch.apply('pods', 'DELETED', pod)
        events = watch.report(watch.boot, 0, NOW)['observations']
        self.assertEqual(sorted({event['kind'] for event in events}), sorted(EMITTED))
        for event in events:
            self.assertEqual(set(event), keys[event['kind']], event)


class RestartTest(Cluster):
    """(a) A rebuilt Runner object reports the same complete snapshot."""

    def test_rebuilding_the_runner_between_calls_keeps_the_complete_snapshot(self):
        warm = binding(task_id=None, task_generation=None)
        warm['layer_id'] = warm['pod_id']
        task = binding()
        first = self.manager()
        self.assertFalse(first.observations(first.watch.boot, 0)['complete'])
        self.send(first, task, '/v2/pods/ensure', capacity_bytes=1 << 30)
        self.send(first, dict(task, pod_generation=2), '/v2/pods/ensure', capacity_bytes=1 << 30)
        self.cluster.pod(warm)
        self.cluster.claim(warm)
        reports = []
        for _ in range(3):
            manager = self.manager()
            before = manager.observations(manager.watch.boot, 0)
            self.assertFalse(before['complete'])
            report = sync(manager)
            self.assertTrue(report['complete'])
            self.assertNotEqual(report['boot'], first.watch.boot)
            reports.append(report['snapshot'])
        self.assertEqual(reports[0], reports[1])
        self.assertEqual(reports[1], reports[2])
        pods = {(row['pod_id'], row['pod_generation']): row for row in reports[0]['pods']}
        self.assertEqual(set(pods), {(task['pod_id'], 2), (warm['pod_id'], 1)})
        self.assertIsNone(pods[(warm['pod_id'], 1)]['task_layer_id'])
        self.assertEqual(pods[(task['pod_id'], 2)]['task_layer_id'], task['layer_id'])
        claims = {item['task_layer_id']: item['claim_uid'] for item in reports[0]['volumes']}
        self.assertEqual(pods[(task['pod_id'], 2)]['claim_uid'], claims[task['layer_id']])
        self.assertEqual([item['name'] for item in reports[0]['nodes']], ['node-a'])
        self.assertEqual(self.cluster.files(), [])

    def test_a_restart_resets_the_cursor_and_reports_a_still_present_end_once(self):
        row = binding()
        pod = self.cluster.pod(row, phase='Failed')
        first = self.manager()
        report = sync(first)
        self.assertEqual([(item['kind'], item['reason']) for item in report['observations']], [('pod_gone', 'lost')])
        self.assertEqual(first.observations(first.watch.boot, report['next'])['observations'], [])
        restarted = self.manager()
        # The server still holds the old boot and cursor: it gets everything since the restart.
        sync(restarted)
        again = restarted.observations(first.watch.boot, report['next'])
        self.assertEqual(again['boot'], restarted.watch.boot)
        self.assertEqual([item['uid'] for item in again['observations']], [pod['metadata']['uid']])
        sync(restarted)
        self.assertEqual(len(restarted.observations(restarted.watch.boot, 0)['observations']), 1)


class WatchTest(Cluster):
    def test_snapshot_rows_come_from_labels_and_exclude_ended_and_admission_pods(self):
        manager = self.manager()
        task = binding()
        pod = self.cluster.pod(task, ready=False)
        claim = self.cluster.claim(task)
        warm = binding(task_id=None, task_generation=None)
        warm['layer_id'] = warm['pod_id']
        spare = self.cluster.pod(warm)
        probe = self.cluster.pod(binding())
        probe['metadata']['labels'][LABEL_ADMISSION] = 'true'
        self.cluster.pod(binding(), phase='Succeeded')
        report = sync(manager)
        rows = {row['pod_id']: row for row in report['snapshot']['pods']}
        self.assertEqual(set(rows), {task['pod_id'], warm['pod_id']})
        self.assertEqual(rows[task['pod_id']], {
            'pod_id': task['pod_id'], 'task_layer_id': task['layer_id'], 'pod_generation': 1,
            'task_generation': 1, 'uid': pod['metadata']['uid'], 'node': 'node-a', 'ready': False,
            'claim_uid': claim['metadata']['uid'], 'reservation': None, 'capacity': None,
        })
        # A Warm Pod is ready once ensure marked this incarnation's node cache and guard checked.
        self.assertFalse(rows[warm['pod_id']]['ready'])
        spare['metadata']['annotations'][POOL_READY] = spare['metadata']['uid']
        manager.watch.apply('pods', 'MODIFIED', spare)
        rows = {row['pod_id']: row for row in manager.observations(manager.watch.boot, 0)['snapshot']['pods']}
        self.assertTrue(rows[warm['pod_id']]['ready'])
        self.assertEqual(report['snapshot']['volumes'], [{
            'task_layer_id': task['layer_id'], 'claim_uid': claim['metadata']['uid'], 'bytes': 1 << 30}])

    def test_the_poll_renews_the_lease_of_every_pod_it_reports(self):
        manager = self.manager()
        task = binding()
        self.cluster.pod(task)
        sync(manager)
        self.assertGreaterEqual(manager.deadlines[(task['pod_id'], 1)], int(time.time()) + 29)

    def test_disconnected_watch_cannot_renew_from_repeated_polls(self):
        manager = self.manager()
        task = binding()
        self.cluster.pod(task)
        with patch('time.time', return_value=NOW):
            sync(manager)
        for elapsed in (20, 40, 80):
            with patch('time.time', return_value=NOW + elapsed):
                report = manager.observations(manager.watch.boot, 0)
            self.assertEqual(report['observed_at'], NOW)
            self.assertEqual(manager.deadlines[(task['pod_id'], 1)], NOW + 30)
        self.assertFalse(manager._has_live_lease(task['pod_id'], 1, NOW + 80))

    def test_list_preserves_ensure_and_changes_while_reporting_real_removals(self):
        manager = self.manager()
        created, existing, removed = binding(), binding(), binding()
        gone = self.cluster.pod(removed)
        pod = self.cluster.pod(existing, ready=False)
        sync(manager)
        del self.cluster.pods[gone['metadata']['name']]
        kube_json = self.cluster.kube_json

        def during_list(args):
            listing = kube_json(args)
            if args[:4] == ['get', 'pods', '-l', 'aidash.run/task-layer']:
                # A delayed GET older than the list cannot undo a real removal.
                manager.watch.apply('pods', 'MODIFIED', gone)
                self.send(manager, created, '/v2/pods/ensure')
                pod['status']['conditions'][0]['status'] = 'True'
                self.cluster.put('pods', pod)
                manager.watch.apply('pods', 'MODIFIED', pod)
            return listing

        with patch.object(self.cluster, 'kube_json', side_effect=during_list):
            manager.watch.sync('pods')
        report = manager.observations(manager.watch.boot, 0)
        self.assertEqual([(event['kind'], event['uid']) for event in report['observations']],
                         [('pod_gone', gone['metadata']['uid'])])
        self.assertEqual({row['pod_id']: row['ready'] for row in report['snapshot']['pods']},
                         {created['pod_id']: True, existing['pod_id']: True})
        self.send(manager, created, '/v2/pods/ensure')

    def test_cursor_returns_only_newer_events(self):
        manager = self.manager()
        sync(manager)
        watch = manager.watch
        watch.apply('nodes', 'DELETED', self.cluster.objects['nodes']['node-a'])
        first = manager.observations(watch.boot, 0)
        self.assertEqual([item['kind'] for item in first['observations']], ['node_gone'])
        watch.apply('nodes', 'ADDED', node('node-b'))
        watch.apply('nodes', 'MODIFIED', dict(node('node-b'), metadata={'name': 'node-b', 'uid': 'other'}))
        later = manager.observations(watch.boot, first['next'])
        self.assertEqual([item['node'] for item in later['observations']], ['node-b'])
        self.assertEqual(later['next'], first['next'] + 1)

    def test_a_node_reboot_or_replacement_is_node_gone(self):
        manager = self.manager()
        watch = manager.watch
        watch.replace('nodes', [node('node-a', 'u1', 'b1')], NOW)
        watch.apply('nodes', 'MODIFIED', node('node-a', 'u1', 'b1'))
        watch.apply('nodes', 'MODIFIED', node('node-a', 'u1', 'b2'))
        watch.apply('nodes', 'MODIFIED', node('node-a', 'u2', 'b2'))
        watch.replace('nodes', [], NOW)
        events = manager.observations(watch.boot, 0)['observations']
        self.assertEqual([(item['kind'], item['node']) for item in events], [('node_gone', 'node-a')] * 3)
        # A reboot ends only the old boot; a replaced or deleted Node object
        # ends every boot of it. No report names the boot that replaced it.
        self.assertEqual([(item['uid'], item['boot_id']) for item in events],
                         [('u1', 'b1'), ('u1', None), ('u2', None)])
        self.assertTrue(all(item['pod_id'] is None and item['pod_generation'] is None for item in events))

    def test_a_grown_claim_is_volume_resized(self):
        manager = self.manager()
        task = binding()
        claim = self.cluster.claim(task)
        sync(manager)
        grown = json.loads(json.dumps(claim))
        grown['spec']['resources']['requests']['storage'] = str(2 << 30)
        manager.watch.apply('volumes', 'MODIFIED', grown)
        self.assertEqual(manager.observations(manager.watch.boot, 0)['observations'], [])
        grown = json.loads(json.dumps(grown))
        grown['status']['capacity']['storage'] = str(2 << 30)
        manager.watch.apply('volumes', 'MODIFIED', grown)
        events = manager.observations(manager.watch.boot, 0)['observations']
        self.assertEqual([(item['kind'], item['bytes'], item['task_layer_id'], item['task_generation'])
                          for item in events], [('volume_resized', 2 << 30, task['layer_id'], 1)])

    def test_settled_at_stays_before_a_call_that_may_create_a_pod(self):
        manager = self.manager()
        sync(manager)
        watch = manager.watch
        for kind in KINDS:
            watch.live[kind] = True
        with patch('task_pod_watch.time.time', return_value=NOW):
            with watch.request():
                # An ensure can take longer than a lease (E2E run 8: 40-70 s).
                # The listed Pods stay current; only absence waits for it.
                report = watch.report(watch.boot, 0, now=NOW + 45)
                self.assertEqual((report['observed_at'], report['settled_at']), (NOW + 45, NOW - 1))
        self.assertEqual((watch.observed_at(NOW + 5), watch.settled_at(NOW + 5)), (NOW + 5, NOW + 5))
        watch.live['pods'] = False
        self.assertLessEqual(watch.observed_at(time.time() + 3600), int(time.time()) + 1)
        self.assertLessEqual(watch.settled_at(time.time() + 3600), int(time.time()) + 1)

    def test_the_guard_proof_is_termination_confirmed(self):
        manager = self.manager()
        task = binding()
        uid = str(uuid4())
        self.cluster.terminate_execution_pod = lambda guard: {'termination_confirmed': guard['pod_uid'] == uid}
        backend = TaskBackend(self.cluster, task, self.root / 'journal')
        backend.terminate_execution_pod({'pod_uid': str(uuid4())})
        backend.terminate_execution_pod({'pod_uid': uid})
        events = manager.observations(manager.watch.boot, 0)['observations']
        self.assertEqual([(item['kind'], item['uid'], item['pod_generation'], item['task_layer_id'])
                          for item in events], [('termination_confirmed', uid, 1, task['layer_id'])])

    def test_a_command_reads_an_oom_end_the_watch_saw(self):
        from execution_pod import ExecutionPodController

        manager = self.manager()
        task = binding()
        pod = self.cluster.pod(task, phase='Failed')
        pod['status']['containerStatuses'][0]['state'] = {'terminated': {'reason': 'OOMKilled'}}
        sync(manager)
        del self.cluster.pods[pod['metadata']['name']]
        controller = ExecutionPodController(TaskBackend(self.cluster, task, self.root / 'journal'),
                                            dict(self.cluster.execution_pods.config))
        record = {'pod': pod['metadata']['name'], 'pod_uid': pod['metadata']['uid']}
        self.assertTrue(controller._pod_oom_killed(record, wait_seconds=0))
        self.assertFalse(controller._pod_oom_killed(dict(record, pod_uid='replacement'), wait_seconds=0))

    def test_observations_carry_warm_pool_size_from_config_or_default(self):
        manager = self.manager()
        self.assertEqual(manager.observations(manager.watch.boot, 0)['warm_pool_size'], 2)
        for valid in (0, 5, 16, 255):
            with self.subTest(warm_pool_size=valid):
                self.cluster.execution_pods.config['warm_pool_size'] = valid
                self.assertEqual(manager.observations(manager.watch.boot, 0)['warm_pool_size'], valid)
        for invalid in (-1, 256, True, '2', None):
            with self.subTest(invalid=invalid):
                self.cluster.execution_pods.config['warm_pool_size'] = invalid
                with self.assertRaises(ValueError):
                    manager.observations(manager.watch.boot, 0)


class CommandTest(Cluster):
    def test_stop_delete_and_release_of_absent_targets_answer_gone(self):
        """(c)"""
        manager = self.manager()
        row = binding()
        self.assertEqual(self.send(manager, row, '/v2/pods/stop'), {'gone': True})
        self.assertEqual(self.send(manager, row, '/v2/pods/delete'), {'gone': True})
        self.assertEqual(self.send(manager, row, '/v2/layer/release', claim_uid=str(uuid4())), {'gone': True})
        self.assertEqual(self.send(manager, row, '/v2/layer/release'), {'gone': True})
        self.assertEqual(self.stopped, [])
        # A claim of the Layer that the server did not name stays.
        claim = self.cluster.claim(row)
        self.assertEqual(self.send(manager, row, '/v2/layer/release', claim_uid=str(uuid4())), {'gone': True})
        self.assertIn(claim['metadata']['name'], self.cluster.claims)
        self.assertFalse(any(call[:2] == ['delete', '--raw'] for call in self.cluster.calls))

    def test_stop_delete_and_release_of_present_targets(self):
        manager = self.manager()
        row = binding()
        self.send(manager, row, '/v2/pods/ensure', capacity_bytes=1 << 30)
        self.assertEqual(self.send(manager, row, '/v2/pods/stop'), {'stopped': True})
        self.assertEqual(self.stopped, [(allocation_key(row), 'stopped')])
        # The claim outlives the Pod; the server deletes it only after it stored the copy.
        claim = self.cluster.claims['task-layer-' + row['layer_id']]
        newer = dict(row, pod_generation=2, task_generation=2)
        self.send(manager, newer, '/v2/pods/ensure', capacity_bytes=1 << 30)
        self.assertEqual(self.send(manager, newer, '/v2/pods/delete'), {'deleted': True})
        self.assertEqual(self.stopped[-1], (allocation_key(newer), 'pod_lost'))
        self.assertEqual(self.send(manager, newer, '/v2/layer/release', claim_uid=claim['metadata']['uid']),
                         {'released': True})
        self.assertEqual(self.cluster.claims, {})
        self.assertEqual(self.send(manager, newer, '/v2/layer/release', claim_uid=claim['metadata']['uid']),
                         {'gone': True})

    def test_release_refuses_a_mounted_layer_and_a_retained_volume(self):
        from execution_pod import ExecutionPodError

        manager = self.manager()
        row = binding()
        self.send(manager, row, '/v2/pods/ensure', capacity_bytes=1 << 30)
        with self.assertRaises(ExecutionPodError) as mounted:
            self.send(manager, row, '/v2/layer/release')
        self.assertEqual(mounted.exception.code, 'purge_unconfirmed')
        self.cluster.pods.clear()
        self.cluster.objects['volumes']['pv-' + row['layer_id']]['spec']['persistentVolumeReclaimPolicy'] = 'Retain'
        with self.assertRaises(ExecutionPodError) as retained:
            self.send(manager, row, '/v2/layer/release')
        self.assertEqual(retained.exception.code, 'purge_unsupported')
        self.assertIn('task-layer-' + row['layer_id'], self.cluster.claims)

    def test_ensure_with_a_missing_named_claim_refuses_layer_gone_and_creates_nothing(self):
        """(d)"""
        from execution_pod import ExecutionPodError

        manager = self.manager()
        row = binding()
        sent = []
        for claim_uid in (str(uuid4()), 'deleted'):
            with self.assertRaises(ExecutionPodError) as gone:
                manager.request(row['task_id'], '/v2/pods/ensure',
                                dict(placement=row, lease_expires_at=lease(), claim_uid=claim_uid),
                                self.cluster.ensure_dispatch(sent))
            self.assertEqual(gone.exception.code, 'layer_gone')
            # A claim under the Layer's name that is not the named one is no substitute.
            self.cluster.claim(row)
        self.assertEqual(sent, [])
        self.assertEqual(list(self.cluster.pods), [])
        self.assertFalse(any(call[0] in ('create', 'patch', 'delete') for call in self.cluster.calls))
        # Without a claim_uid the Layer's claim is created (from restore or the Space Base).
        self.cluster.claims.clear()
        manager.request(row['task_id'], '/v2/pods/ensure',
                        dict(placement=row, lease_expires_at=lease(), restore='sha256:' + 'a' * 64),
                        self.cluster.ensure_dispatch(sent))
        self.assertEqual([path for path, _ in sent], ['/v2/pods/ensure'])
        self.assertIn('task-layer-' + row['layer_id'], self.cluster.claims)

    def test_the_controller_refuses_a_named_claim_it_cannot_find(self):
        from execution_pod import ExecutionPodController, ExecutionPodError

        row = binding()
        backend = Mock(root=self.root / 'journal', binding=row)
        controller = ExecutionPodController(backend, dict(
            namespace='sandbox', runtime_class='gvisor', resolved_image_source='imageVolume',
            helper_image='helper@sha256:' + 'b' * 64, claim_name='task-layer-' + row['layer_id']), admitted=True)
        controller._get = lambda *_: None
        settings = dict(scratch_space_id=allocation_key(row), placement=row, image='guest@sha256:' + 'a' * 64,
                        cpu=1, memory_bytes=2 << 30, capacity_bytes=5 << 30, docker_enabled=False,
                        claim_uid=str(uuid4()))
        with patch('task_pods.prepare_node_cache'), self.assertRaises(ExecutionPodError) as gone:
            controller.ensure(settings)
        self.assertEqual(gone.exception.code, 'layer_gone')
        self.assertFalse(any(call.args[0][0] == 'create' for call in backend.kube.call_args_list))


class NoJournalTest(Cluster):
    """(e) Real ExecutionPodController on the Task Pod path writes only allowed operation records."""

    FORBIDDEN_ENTRIES = frozenset((
        'placement.json', 'incarnation', 'claim.json', 'storage.json',
        'execution-v2-spaces', 'waiting-release',
    ))

    def _real_cluster(self):
        import sys
        from execution_pod import v2_network_policy

        config = {
            'enabled': True,
            'namespace': 'sandbox',
            'runtime_class': 'aidash-gvisor',
            'helper_image': 'helper@sha256:' + 'b' * 64,
            'image_source': 'nodeCache',
            'resolved_image_source': 'imageVolume',
            'proxy_endpoint': 'https://10.0.0.1:8443',
            'proxy_namespace': 'proxy',
            'proxy_selector': {'app': 'proxy'},
            'node_guard': [],
            'cache_node': 'node-a',
            'cache_command': [sys.executable, '-c', 'pass'],
        }
        cluster = FakeKube(self.root, config=config, auto_ready=True)
        cluster.put('nodes', node('node-a'))
        cluster.put('networkpolicies', v2_network_policy(config))
        return cluster

    def _run_real_pod_patches(self, cluster):
        from contextlib import ExitStack
        import io
        from helper_protocol import HELPER_PROTOCOL
        from layer_checkpoint import empty_archive

        def fake_drain(argv, environment, output_limit, timeout, on_output=None, **kwargs):
            import hashlib
            import hmac

            idx = argv.index('supervise')
            operation_id, run_id = argv[idx + 3], argv[idx + 4]
            outcome = {
                'operation_id': operation_id, 'run_id': run_id,
                'status': 'completed', 'exit_code': 0,
                'protocol_version': HELPER_PROTOCOL,
            }
            input_data = kwargs.get('input_data') or b''
            if 'proof-stdin' in argv and input_data:
                key = input_data.splitlines()[0]
                data = json.dumps(outcome, sort_keys=True, separators=(',', ':')).encode()
                outcome['auth'] = hmac.new(key, data, hashlib.sha256).hexdigest()
            cluster.command_results[operation_id] = outcome
            return {
                'exit_code': 0, 'transport_timed_out': False,
                'output': {'stdout': 'b2s=', 'stderr': '', 'truncated': False},
            }

        import subprocess
        real_popen = subprocess.Popen

        def fake_popen(cmd, *args, **kwargs):
            if 'checkpoint-layer' not in cmd and 'read-layer' not in cmd:
                return real_popen(cmd, *args, **kwargs)
            archive = empty_archive()
            return SimpleNamespace(
                stdin=io.BytesIO(),
                stdout=io.BytesIO(archive),
                returncode=0,
                wait=lambda timeout=None: 0,
                kill=lambda: None,
                __enter__=lambda self=None: self,
                __exit__=lambda *_: False,
            )

        stack = ExitStack()
        stack.enter_context(patch('execution_pod.ExecutionPodController._verify_ingress_pod'))
        stack.enter_context(patch('execution_pod.drain_process', side_effect=fake_drain))
        stack.enter_context(patch('layer_checkpoint.subprocess.Popen', side_effect=fake_popen))
        return stack

    def _assert_only_allowed_journal_entries(self, cluster, *, allow_operations=True):
        import re
        for path in cluster.root.rglob('*'):
            self.assertNotIn(path.name, self.FORBIDDEN_ENTRIES, f'forbidden journal entry: {path}')
        op_re = re.compile(r'^task-pods/[0-9a-f-]+/task-[0-9a-f-]+-\d+/execution-v2/[0-9a-f-]+(?:\.left)?\.json$')
        base_re = re.compile(r'^task-pods/base-transfer/.+')
        unexpected = []
        for rel in cluster.files():
            if allow_operations and op_re.fullmatch(rel):
                continue
            if base_re.fullmatch(rel):
                continue
            unexpected.append(rel)
        self.assertEqual(unexpected, [], f'unexpected journal files: {unexpected}')

    def _wait_command(self, manager, row, operation_id):
        from handler_fixture import Handler
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            res = manager.request(
                row['task_id'], '/v2/commands/result',
                dict(placement=row, lease_expires_at=lease(), operation_id=operation_id),
                Handler.dispatch_pod,
            )
            if res['status'] in ('completed', 'failed', 'cancelled', 'timed_out', 'interrupted'):
                return res
            time.sleep(0.01)
        self.fail(f'command {operation_id} did not settle')

    def test_no_task_pod_path_writes_a_file(self):
        from handler_fixture import Handler
        from task_pods import pv_pool_id

        cluster = self._real_cluster()
        manager = TaskPods(cluster)
        cluster.task_pods = manager
        row = dict(binding(), capacity=dict(cpu_millis=1000, memory_bytes=2 << 30, storage_bytes=1 << 30))
        grown = dict(row, capacity=dict(row['capacity'], storage_bytes=2 << 30))
        ensure_body = dict(
            image='guest@sha256:' + 'a' * 64, cpu=1, memory_bytes=2 << 30,
            capacity_bytes=1 << 30, docker_enabled=False,
        )
        op_id = str(uuid4())
        with self._run_real_pod_patches(cluster):
            manager.request(row['task_id'], '/v2/pods/ensure',
                            dict(ensure_body, placement=row, lease_expires_at=lease()),
                            Handler.dispatch_pod)
            manager.request(grown['task_id'], '/v2/commands/submit',
                            dict(placement=grown, lease_expires_at=lease(),
                                 operation_id=op_id, run_id='run-1', code='true', timeout_seconds=30),
                            Handler.dispatch_pod)
            self.assertEqual(self._wait_command(manager, grown, op_id)['status'], 'completed')
            manager.request(grown['task_id'], '/v2/files/clear-thread',
                            dict(placement=grown, lease_expires_at=lease(), thread_id=str(uuid4()),
                                 wipe_ticket='1', settings={'scratch_space_id': grown['scratch_space_id']}),
                            Handler.dispatch_pod)
            manager.request(grown['task_id'], '/v2/files/clear-status',
                            dict(placement=grown, lease_expires_at=lease(), thread_id=str(uuid4()),
                                 wipe_ticket='1'),
                            Handler.dispatch_pod)
            sync(manager)
            pod = cluster.pods[cluster.pod_name(row)]
            claim = cluster.claims['task-layer-' + row['layer_id']]
            volume = cluster.objects['volumes']['pv-' + claim['metadata']['name']]
            volume['spec'].update(storageClassName='topolvm', csi={'driver': 'topolvm.io'})
            expand = dict(pod_id=row['pod_id'], generation=1, layer_id=row['layer_id'],
                          claim_uid=claim['metadata']['uid'], pool_id=pv_pool_id(volume, claim, pod),
                          target_bytes=3 << 30)
            self.assertEqual(manager.expand(expand)['requested_bytes'], 3 << 30)
            manager.request(grown['task_id'], '/v2/pods/stop',
                            dict(placement=grown, lease_expires_at=lease()),
                            Handler.dispatch_pod)
            stream = manager.request(grown['task_id'], '/v2/layer/checkpoint',
                                     dict(placement=grown, lease_expires_at=lease(),
                                          checkpoint={'of': 'final', 'id': 1}),
                                     Handler.dispatch_pod)
            b''.join(stream.chunks)
            manager.request(grown['task_id'], '/v2/layer/release',
                            dict(placement=grown, lease_expires_at=lease(),
                                 claim_uid=claim['metadata']['uid']),
                            Handler.dispatch_pod)
        TaskPods(cluster).observations('', 0)
        self._assert_only_allowed_journal_entries(cluster, allow_operations=True)

    def test_admission_probe_writes_no_journal_files(self):
        from control import Runner
        from execution_pod import ExecutionPodController

        cluster = self._real_cluster()
        runner = object.__new__(Runner)
        runner.root = cluster.root
        runner.config = {'image': 'guest@sha256:' + 'a' * 64, 'cpu': 2, 'memory_bytes': 2 << 30,
                         'node_guard': []}
        runner.command = cluster.command
        runner.environment = cluster.environment
        runner.kube = cluster.kube
        runner.kube_json = cluster.kube_json
        runner.prepare_helper_exec = cluster.prepare_helper_exec
        runner.guard_execution_pod = cluster.guard_execution_pod
        runner.terminate_execution_pod = cluster.terminate_execution_pod
        runner.execution_pods = ExecutionPodController(runner, dict(cluster.execution_pods.config), admitted=False)
        runner.task_pods = TaskPods(runner)
        runner.proven = True  # Activation follows a passed isolation proof (#1944).

        with self._run_real_pod_patches(cluster), patch('task_pods.select_image_source', return_value='imageVolume'):
            runner.activate_execution_pods()
            self.assertTrue(runner.execution_pods.admitted)
            self._assert_only_allowed_journal_entries(cluster, allow_operations=False)

            # Even when admission cleanup fails with purge_unconfirmed, nothing is written to the journal.
            cluster.delete_pvc_error = 'Error from server (Conflict): simulated pending pvc'
            with patch('control.time.sleep'):
                runner.activate_execution_pods()
            self.assertFalse(runner.execution_pods.admitted)
            self._assert_only_allowed_journal_entries(cluster, allow_operations=False)

    def test_runner_rebuild_mid_task_succeeds_without_space_journal(self):
        from handler_fixture import Handler

        cluster = self._real_cluster()
        first = TaskPods(cluster)
        cluster.task_pods = first
        row = dict(binding(), capacity=dict(cpu_millis=1000, memory_bytes=2 << 30, storage_bytes=1 << 30))
        ensure_body = dict(
            image='guest@sha256:' + 'a' * 64, cpu=1, memory_bytes=2 << 30,
            capacity_bytes=1 << 30, docker_enabled=False,
        )
        op1, op2 = str(uuid4()), str(uuid4())
        with self._run_real_pod_patches(cluster):
            first.request(row['task_id'], '/v2/pods/ensure',
                          dict(ensure_body, placement=row, lease_expires_at=lease()),
                          Handler.dispatch_pod)
            first.request(row['task_id'], '/v2/commands/submit',
                          dict(placement=row, lease_expires_at=lease(),
                               operation_id=op1, run_id='run-1', code='true', timeout_seconds=30),
                          Handler.dispatch_pod)
            self.assertEqual(self._wait_command(first, row, op1)['status'], 'completed')

            # Rebuild the Runner (fresh TaskPods with empty in-memory state) mid-Task.
            rebuilt = TaskPods(cluster)
            cluster.task_pods = rebuilt
            rebuilt.request(row['task_id'], '/v2/commands/submit',
                            dict(placement=row, lease_expires_at=lease(),
                                 operation_id=op2, run_id='run-1', code='true', timeout_seconds=30),
                            Handler.dispatch_pod)
            self.assertEqual(self._wait_command(rebuilt, row, op2)['status'], 'completed')
            rebuilt.request(row['task_id'], '/v2/pods/stop',
                            dict(placement=row, lease_expires_at=lease()),
                            Handler.dispatch_pod)
            self.assertTrue(cluster.terminated_guards)
            events = rebuilt.observations(rebuilt.watch.boot, 0)['observations']
            self.assertTrue(any(e['kind'] == 'termination_confirmed' for e in events))
            claim = cluster.claims['task-layer-' + row['layer_id']]
            stream = rebuilt.request(row['task_id'], '/v2/layer/checkpoint',
                                     dict(placement=row, lease_expires_at=lease(),
                                          checkpoint={'of': 'final', 'id': 1}),
                                     Handler.dispatch_pod)
            b''.join(stream.chunks)
            rebuilt.request(row['task_id'], '/v2/layer/release',
                            dict(placement=row, lease_expires_at=lease(),
                                 claim_uid=claim['metadata']['uid']),
                            Handler.dispatch_pod)
        self._assert_only_allowed_journal_entries(cluster, allow_operations=True)


class ObservationRouteTest(TestCase):
    def test_the_poll_route_answers_the_contract_shape(self):
        import http.client
        import threading
        from http.server import ThreadingHTTPServer
        from handler_fixture import Handler

        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        cluster = FakeKube(folder.name)
        manager = TaskPods(cluster)
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        server.runner = SimpleNamespace(task_pods=manager, token='t' * 32)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

        def get(query):
            conn = http.client.HTTPConnection('127.0.0.1', server.server_port)
            conn.request('GET', '/v3/task-pods/observations' + query, headers={'Authorization': 'Bearer ' + 't' * 32})
            resp = conn.getresponse()
            body = json.loads(resp.read())
            conn.close()
            return resp.status, body

        status, body = get('?boot=&after=0')
        self.assertEqual(status, 200)
        self.assertEqual(set(body), {'boot', 'next', 'observed_at', 'settled_at', 'complete', 'snapshot',
                                     'observations', 'warm_pool_size'})
        self.assertEqual(body['warm_pool_size'], 2)
        cluster.execution_pods.config['warm_pool_size'] = 5
        self.assertEqual(get('?boot=&after=0')[1]['warm_pool_size'], 5)
        self.assertEqual(set(body['snapshot']), {'pods', 'volumes', 'nodes'})
        self.assertEqual((body['boot'], body['complete']), (manager.watch.boot, False))
        self.assertEqual(get('?boot=%s&after=%d' % (body['boot'], body['next']))[0], 200)
        self.assertEqual(get('?after=-1')[0], 400)
        for removed in ('/v3/task-pods/leases', ):
            conn = http.client.HTTPConnection('127.0.0.1', server.server_port)
            conn.request('GET', removed, headers={'Authorization': 'Bearer ' + 't' * 32})
            self.assertEqual(conn.getresponse().status, 404)
            conn.close()
