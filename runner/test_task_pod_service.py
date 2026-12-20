"""Task Pod renewal fields and the per-tick reservation service (#1503)."""

import json
import unittest
from collections import Counter
from itertools import product
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from control import scratch_resource_name
from runner_journal import save
from task_pods import allocation_key

MiB = 1 << 20
GiB = 1 << 30
NOW = 1_800_000_000.0


def binding():
    return dict(
        pod_id=str(uuid4()),
        pod_generation=1,
        task_id=str(uuid4()),
        task_generation=1,
        layer_id=str(uuid4()),
        scratch_space_id=str(uuid4()),
        base_manifest='a' * 64,
        manifest_bytes=2,
    )


def policy(**changes):
    value = dict(start_cpu_millis=250, floor_cpu_millis=100,
                 start_memory_bytes=512 * MiB, floor_memory_bytes=256 * MiB)
    value.update(changes)
    return value


def live_pod(b, *, phase='Running', conditions=None, requests=None, limits=None,
             reservation=None, epoch='1', container_state=None):
    requests = requests or {'cpu': '250m', 'memory': str(512 * MiB)}
    limits = limits or {'cpu': '1', 'memory': str(2 * GiB)}
    annotations = {'aidash.run/task-placement': json.dumps(b), 'aidash.run/epoch': epoch}
    if reservation is not None:
        annotations['aidash.run/task-reservation'] = json.dumps(reservation)
    return {
        'metadata': {
            'name': scratch_resource_name(allocation_key(b)),
            'uid': str(uuid4()),
            'annotations': annotations,
            'creationTimestamp': '2026-12-11T00:00:00Z',
        },
        'spec': {
            'nodeName': 'node',
            'resources': {'requests': requests, 'limits': limits},
            'containers': [{'name': 'execution', 'image': 'helper@sha256:' + 'b' * 64}],
            'initContainers': [{'name': 'helpers', 'image': 'helper@sha256:' + 'b' * 64}],
        },
        'status': {
            'phase': phase,
            'conditions': conditions if conditions is not None else [
                {'type': 'Ready', 'status': 'True'}],
            'containerStatuses': [{
                'name': 'execution',
                'containerID': 'containerd://' + 'c' * 64,
                'state': container_state or {'running': {}},
                'restartCount': 0,
            }],
            'startTime': '2026-12-11T00:00:00Z',
        },
    }


class TaskPodServiceTest(unittest.TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)

    def manager(self, *, kube=None, usage=None, items=()):
        from task_pods import TaskPods

        runner = SimpleNamespace(
            root=self.root,
            kube_json=lambda _: {'items': list(items)},
            kube=kube or (lambda *a, **k: SimpleNamespace(returncode=0, stderr=b'')),
            guard_pod_usage=usage or (lambda *a: {
                'memory_current_bytes': 100 * MiB, 'memory_peak_bytes': 100 * MiB,
                'memory_limit_bytes': 2 * GiB, 'cpu_usage_usec': 0, 'sampled_at': NOW}),
            execution_pods=SimpleNamespace(config={'namespace': 'sandbox'}, capacity_metrics=lambda: {
                'unavailable': Counter(), 'crashes_last_hour': Counter(),
                'oldest_seconds': {}, 'max_crashes_last_hour': 0,
                'sampled': 0, 'over_memory': 0}),
        )
        return TaskPods(runner)

    def place(self, manager, b, *, stopped=None):
        folder = manager.root / b['pod_id']
        folder.mkdir(parents=True, exist_ok=True)
        save(folder / 'placement.json', b)
        if stopped is not None:
            journal = folder / allocation_key(b)
            journal.mkdir(parents=True, exist_ok=True)
            save(journal / 'stopped.json', {'reason': stopped})
        return folder

    def test_renewals_report_the_pod_level_reservation_and_capacity_wait(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b)
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'False'},
            {'type': 'PodScheduled', 'status': 'False', 'reason': 'Unschedulable'},
        ])
        rows = manager.renewals({'items': [pod]})['pods']
        self.assertEqual(rows, [{
            'pod_id': b['pod_id'], 'generation': 1, 'ready': False,
            'reservation': {'cpu_millis': 250, 'memory_bytes': 512 * MiB},
            'capacity': 'unschedulable',
        }])

    def test_a_deferred_resize_is_a_capacity_wait(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b)
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'True'},
            {'type': 'PodResizePending', 'status': 'True', 'reason': 'Deferred'},
        ])
        row = manager.renewals({'items': [pod]})['pods'][0]
        self.assertEqual(row['capacity'], 'resize_deferred')
        self.assertTrue(row['ready'])

    def test_an_evicted_oom_end_is_a_capacity_wait_while_the_pod_exists(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='pod_oom')
        pod = live_pod(b, phase='Failed')
        pod['status']['containerStatuses'][0]['state'] = {'terminated': {'reason': 'OOMKilled'}}
        rows = manager.renewals({'items': [pod]})['pods']
        # Local stop and kubelet evidence describe a single incarnation.
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]['ended'], 'lost')
        self.assertEqual(rows[0]['capacity'], 'evicted')
        self.assertNotIn('gone', rows[0])

    def test_a_stopped_oom_pod_that_still_exists_keeps_its_capacity_wait(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='pod_oom')
        row = manager.renewals({'items': [live_pod(b)]})['pods'][0]
        self.assertEqual(row['capacity'], 'evicted')
        self.assertNotIn('gone', row)

    def test_an_evicted_oom_end_is_gone_without_a_capacity_wait_once_deleted(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='pod_evicted')
        row = manager.renewals({'items': []})['pods'][0]
        self.assertEqual(row['ended'], 'lost')
        self.assertTrue(row['gone'])
        self.assertNotIn('capacity', row)

    def test_kubelet_eviction_survives_external_deletion_and_runner_restart(self):
        for cause in ('Evicted', 'OOMKilled'):
            with self.subTest(cause=cause):
                b = binding()
                manager = self.manager()
                self.place(manager, b)
                pod = live_pod(b, phase='Failed', container_state={'terminated': {'reason': cause}})
                if cause == 'Evicted':
                    pod['status']['reason'] = cause
                rows = manager.renewals({'items': [pod]})['pods']
                row = next(item for item in rows if item['pod_id'] == b['pod_id'])
                self.assertEqual(row['capacity'], 'evicted')
                restarted = self.manager()
                for _ in range(2):
                    gone = [item for item in restarted.renewals({'items': []})['pods']
                            if item['pod_id'] == b['pod_id']]
                    self.assertEqual(gone, [dict(pod_id=b['pod_id'], generation=1,
                                                 ready=False, ended='lost', gone=True)])

    def retirement_fixture(self, b, live, deletions, *, guard_available=True):
        def kube(args, data=None, **kwargs):
            if args[0] == 'get':
                obj = ({'metadata': {'uid': 'node-uid'}} if args[1] == 'node'
                       else next(iter(live['items']), None))
                return SimpleNamespace(stdout=json.dumps(obj).encode() if obj else b'')
            if args[0] == 'delete':
                uid = json.loads(data)['preconditions']['uid']
                deletions.append(uid)
                live['items'][:] = [p for p in live['items'] if p['metadata']['uid'] != uid]
            return SimpleNamespace(returncode=0)

        manager = self.manager(kube=kube)
        runner = manager.runner
        runner.command, runner.environment = ['kubectl'], {}
        runner.token, runner.task_pods = 'local-test', manager
        runner.prepare_helper_exec = lambda args: (args, b'')
        runner.execution_pods.admitted = False
        runner.terminate_execution_pod = lambda guard: {'termination_confirmed': guard_available}
        folder = manager.root / b['pod_id']
        if not (folder / 'placement.json').exists():
            self.place(manager, b)
        controller = manager.controller(b)
        key = allocation_key(b)
        path = folder / key / 'execution-v2-spaces' / (scratch_resource_name(key) + '.json')
        if not path.exists() and live['items'] and live['items'][0]['status']['phase'] != 'Pending':
            controller.touch_space(key, now=NOW)
            state = json.loads(path.read_bytes())
            state['guard'] = dict(cluster_node='node', node_uid='node-uid',
                                  pod_uid=live['items'][0]['metadata']['uid'], terminated=False)
            save(path, state)
        return manager, controller

    def test_terminal_incarnation_is_retired_by_uid_only(self):
        deletions = []
        b = binding()
        pod = live_pod(b, phase='Failed', container_state={'terminated': {'reason': 'OOMKilled'}})
        live = {'items': [pod]}
        manager, _ = self.retirement_fixture(b, live, deletions)
        manager.renewals(live)
        manager.service(live, now=NOW)
        self.assertEqual(deletions, [pod['metadata']['uid']])
        pod['metadata']['uid'] = str(uuid4())
        live['items'].append(pod)
        manager.service(live, now=NOW + 10)
        self.assertEqual(len(deletions), 1)
        self.assertTrue(manager.renewals(live)['pods'][0]['gone'])

    def test_service_before_command_preserves_only_the_matching_execution_oom(self):
        b = binding()
        pod = live_pod(b, phase='Failed', container_state={'terminated': {'reason': 'OOMKilled'}})
        live = {'items': [pod]}
        manager, controller = self.retirement_fixture(b, live, [])
        op = str(uuid4())
        record = dict(operation_id=op, scratch_space_id=allocation_key(b), run_id=str(uuid4()),
                      pod=pod['metadata']['name'], pod_uid=pod['metadata']['uid'], status='running')
        save(controller._command_path(op), record)
        manager.renewals(live)
        manager.service(live, now=NOW)
        self.assertFalse(live['items'])
        self.assertEqual(controller.command_result(op)['error_code'], 'memory_limit_exceeded')
        _, restarted = self.retirement_fixture(b, live, [])
        self.assertTrue(restarted._fail_for_pod_memory(record))
        self.assertFalse(restarted._pod_oom_killed(dict(record, pod_uid='replacement')))
        result = restarted.command_result(op)
        self.assertEqual((result['error_code'], result['exit_code']), ('memory_limit_exceeded', 137))

    def test_guard_outage_during_eviction_allows_a_successor_after_restart(self):
        from execution_pod import STOP_RETRY_SECONDS

        b = binding()
        pod = live_pod(b, phase='Failed', container_state={'terminated': {'reason': 'Evicted'}})
        live = {'items': [pod]}
        deletions = []
        manager, _ = self.retirement_fixture(b, live, deletions, guard_available=False)
        # Service and renewal are independent loops. Service sees this eviction first.
        with patch('time.time', return_value=NOW):
            manager.service(live, now=NOW)
        self.assertFalse(deletions, 'guard failure must not bypass the normal deletion journal')
        self.assertEqual(manager.renewals(live)['pods'][0]['capacity'], 'evicted')
        restarted, controller = self.retirement_fixture(b, live, deletions, guard_available=False)
        later = NOW + STOP_RETRY_SECONDS + 10
        with patch('time.time', return_value=later):
            restarted.service(live, now=later)
            self.assertEqual(deletions, [pod['metadata']['uid']])
            self.assertFalse(controller._pod_oom_killed({'pod': pod['metadata']['name'],
                                                         'pod_uid': pod['metadata']['uid']}))
            for _ in range(2):
                self.assertTrue(restarted.renewals(live)['pods'][0]['gone'])
            self.assertTrue(self.ensure_successor(restarted, b, later)['accepted'])
        self.assertEqual(len(deletions), 1)

    def pending_retirement(self):
        b = binding()
        pod = live_pod(b, phase='Pending', conditions=[
            {'type': 'PodScheduled', 'status': 'False', 'reason': 'Unschedulable'}])
        pod['spec'].pop('nodeName')
        pod['status'].update(initContainerStatuses=[], containerStatuses=[])
        live, deletions = {'items': [pod]}, []
        manager, controller = self.retirement_fixture(b, live, deletions)
        controller.touch_space(allocation_key(b), now=NOW)
        self.assertEqual(manager.renewals(live)['pods'][0]['capacity'], 'unschedulable')
        return b, pod, live, deletions, manager

    def ensure_successor(self, manager, b, now):
        new = dict(b, pod_generation=2, task_generation=2)
        with patch('time.time', return_value=now):
            return manager.request(b['task_id'], '/v2/pods/ensure',
                                   dict(placement=new, lease_expires_at=int(now) + 30),
                                   lambda controller, route, body: {'accepted': True})

    def assert_retired_after_restart(self, b, live, deletions, uid, *, after=3600):
        restarted, _ = self.retirement_fixture(b, live, deletions)
        for _ in range(2):
            rows = [row for row in restarted.renewals(live)['pods'] if row['pod_id'] == b['pod_id']]
            self.assertEqual(rows, [dict(pod_id=b['pod_id'], generation=1,
                                         ready=False, ended='lost', gone=True)])
        self.assertTrue(self.ensure_successor(restarted, b, NOW + after)['accepted'])
        self.assertEqual(deletions, [uid] if uid else [])

    def pre_init_eviction(self):
        b, pod, live, deletions, manager = self.pending_retirement()
        pod['spec']['nodeName'] = 'node'
        pod['status'].update(phase='Failed', reason='Evicted', conditions=[])
        return b, pod, live, deletions, manager

    def test_eviction_before_guard_registration_releases_the_capacity_wait(self):
        b, pod, live, deletions, manager = self.pre_init_eviction()
        self.assertEqual(manager.renewals(live)['pods'][0]['capacity'], 'evicted')
        manager.service(live, now=NOW)
        self.assertEqual(deletions, [pod['metadata']['uid']])
        self.assert_retired_after_restart(b, live, deletions, pod['metadata']['uid'])

    def test_external_pre_init_eviction_allows_a_successor_after_restart(self):
        for when in ('before service', 'get', 'delete'):
            with self.subTest(when=when):
                self.assert_external_eviction_recovers(when, monitor_first=True)
        self.assert_external_eviction_recovers('delete', monitor_first=False)

    def assert_external_eviction_recovers(self, when, *, monitor_first):
        b, pod, live, deletions, manager = self.pre_init_eviction()
        if monitor_first:
            rows = manager.renewals(live)['pods']
            report = next(row for row in rows if row['pod_id'] == b['pod_id'])
            self.assertEqual(report['capacity'], 'evicted')
        kube = manager.runner.kube

        def remove_externally(args, *rest, **kwargs):
            if args[0] == when:
                live['items'].clear()
                if when == 'delete':
                    raise RuntimeError('Error from server (NotFound): Pod already removed')
            return kube(args, *rest, **kwargs)

        if when == 'before service':
            live['items'].clear()
        with patch.object(manager.runner, 'kube', remove_externally):
            manager.service(live, now=NOW)
        self.assertFalse(live['items'])
        self.assert_retired_after_restart(b, live, deletions, uid=None, after=60)

    def timeout_delete(self, manager, live, pod):
        kube = manager.runner.kube
        attempts = []

        def timeout(args, data=None, **kwargs):
            if args[0] == 'delete':
                attempts.append(json.loads(data)['preconditions']['uid'])
                raise TimeoutError('delete outcome unknown')
            return kube(args, data, **kwargs)

        with patch.object(manager.runner, 'kube', timeout):
            manager.service(live, now=NOW)
        self.assertEqual(attempts, [pod['metadata']['uid']])
        self.assertEqual(live['items'], [pod])

    def test_pre_init_eviction_recovers_after_delete_timeout_without_conflict(self):
        b, pod, live, deletions, manager = self.pre_init_eviction()
        manager.renewals(live)
        self.timeout_delete(manager, live, pod)
        live['items'].clear()
        self.assert_retired_after_restart(b, live, deletions, uid=None, after=60)

    def test_pending_delete_conflict_survives_later_pre_init_eviction(self):
        from execution_pod import ExecutionPodError

        b, pod, live, deletions, manager = self.pending_retirement()
        manager.retire(b['pod_id'], b['pod_generation'])
        self.timeout_delete(manager, live, pod)
        manager.renewals({'items': [self.conflicting_pod(pod, 'uid')]})
        pod['status'].update(phase='Failed', reason='Evicted', conditions=[])
        manager.renewals(live)
        live['items'].clear()
        restarted, _ = self.retirement_fixture(b, live, deletions)
        with self.assertRaises(ExecutionPodError) as denied:
            self.ensure_successor(restarted, b, NOW + 60)
        self.assertEqual(denied.exception.code, 'termination_unconfirmed')

    def test_contradictory_eviction_observation_stays_fenced_after_disappearance(self):
        from execution_pod import ExecutionPodError

        sources = ('lookup', 'monitor', 'service', 'during get', 'during delete', 'during wait')
        changes = ('uid', 'execution', 'terminated')
        retirements = ('evicted', 'evicted timeout', 'pending timeout')
        for source, change, retirement in product(sources, changes, retirements):
            with self.subTest(source=source, change=change, retirement=retirement):
                if retirement == 'pending timeout':
                    b, pod, live, deletions, manager = self.pending_retirement()
                    manager.retire(b['pod_id'], b['pod_generation'])
                else:
                    b, pod, live, deletions, manager = self.pre_init_eviction()
                    manager.renewals(live)
                if retirement != 'evicted':
                    self.timeout_delete(manager, live, pod)
                self.observe_conflict(manager, source, live, self.conflicting_pod(pod, change))
                issued = source in ('during delete', 'during wait')
                self.assertEqual(deletions, [pod['metadata']['uid']] if issued else [])
                live['items'].clear()
                restarted, _ = self.retirement_fixture(b, live, deletions)
                with self.assertRaises(ExecutionPodError) as denied:
                    self.ensure_successor(restarted, b, NOW + 3600)
                self.assertEqual(denied.exception.code, 'termination_unconfirmed')

    @staticmethod
    def conflicting_pod(pod, change):
        if change == 'uid':
            return dict(pod, metadata=dict(pod['metadata'], uid=str(uuid4())))
        container = {'name': 'execution', 'containerID': 'containerd://' + 'a' * 64}
        if change == 'terminated':
            container['state'] = {'terminated': {'exitCode': 1}}
            status = dict(phase='Failed', reason='Evicted', containerStatuses=[container])
        else:
            status = dict(phase='Running', containerStatuses=[container])
        return dict(pod, status=status)

    def observe_conflict(self, manager, source, live, other):
        if source == 'monitor':
            manager.renewals({'items': [other]})
            return
        if source == 'service':
            manager.service({'items': [other]}, now=NOW)
            return
        kube = manager.runner.kube

        def observe(args, *rest, **kwargs):
            if source == 'lookup' and args[0] == 'get':
                live['items'] = [other]
            elif source == 'during ' + args[0]:
                manager.renewals({'items': [other]})
                if args[0] == 'get':
                    live['items'].clear()
            return kube(args, *rest, **kwargs)

        with patch.object(manager.runner, 'kube', observe):
            manager.service(live, now=NOW)

    def test_external_pre_init_eviction_proof_must_match_the_incarnation(self):
        from execution_pod import ExecutionPodError

        for field, wrong in (('uid', str(uuid4())), ('generation', 2)):
            with self.subTest(field=field):
                b, pod, live, deletions, manager = self.pre_init_eviction()
                manager.renewals(live)
                path = manager.controller(b).backend.root / 'evicted.json'
                save(path, {**json.loads(path.read_bytes()), field: wrong})
                live['items'].clear()
                restarted, _ = self.retirement_fixture(b, live, deletions)
                with self.assertRaises(ExecutionPodError) as denied:
                    self.ensure_successor(restarted, b, NOW + 60)
                self.assertEqual(denied.exception.code, 'termination_unconfirmed')
                self.assertFalse(deletions)

    def test_unguarded_eviction_with_execution_evidence_stays_fenced(self):
        from execution_pod import ExecutionPodError

        for field, container in (
                ('containerStatuses', {'name': 'execution', 'lastState': {'terminated': {'exitCode': 1}}}),
                ('initContainerStatuses', {'name': 'image-root', 'state': {'running': {}}}),
                ('initContainerStatuses', {'name': 'helpers', 'state': {'terminated': {'exitCode': 0}}})):
            with self.subTest(container=container):
                b, pod, live, deletions, manager = self.pre_init_eviction()
                pod['status'][field] = [container]
                with patch('time.time', return_value=NOW):
                    manager.service(live, now=NOW)
                self.assertFalse(deletions)
                live['items'].clear()
                restarted, _ = self.retirement_fixture(b, live, deletions)
                with self.assertRaises(ExecutionPodError) as denied:
                    self.ensure_successor(restarted, b, NOW + 3600)
                self.assertEqual(denied.exception.code, 'termination_unconfirmed')

    def test_pending_delete_recovers_lost_reply_after_restart(self):
        self.assert_pending_delete_recovers('delete')

    def test_pending_delete_recovers_failed_wait_after_restart(self):
        self.assert_pending_delete_recovers('wait')

    def assert_pending_delete_recovers(self, lost):
        b, pod, live, deletions, manager = self.pending_retirement()
        manager.retire(b['pod_id'], b['pod_generation'])
        kube = manager.runner.kube

        def lose_reply(args, *rest, **kwargs):
            result = kube(args, *rest, **kwargs)
            if args[0] == lost or (args[0] == 'get' and deletions):
                raise TimeoutError('reply lost after deletion')
            return result

        with patch.object(manager.runner, 'kube', lose_reply), patch('time.time', return_value=NOW):
            manager.service(live, now=NOW)
        self.assertEqual(deletions, [pod['metadata']['uid']])
        self.assert_retired_after_restart(b, live, deletions, pod['metadata']['uid'])

    def test_pending_delete_survives_a_lost_stop_receipt(self):
        b, pod, live, deletions, manager = self.pending_retirement()
        manager.retire(b['pod_id'], b['pod_generation'])
        with patch.object(manager.controller(b).backend, 'mark_stopped', side_effect=OSError('receipt lost')):
            manager.service(live, now=NOW)
        self.assert_retired_after_restart(b, live, deletions, pod['metadata']['uid'])

    def test_refused_pending_delete_does_not_prove_a_later_disappearance(self):
        from execution_pod import ExecutionPodError

        b, pod, live, deletions, manager = self.pending_retirement()
        manager.retire(b['pod_id'], b['pod_generation'])
        kube = manager.runner.kube

        def refuse(args, *rest, **kwargs):
            if args[0] == 'delete':
                raise RuntimeError('Error from server (Forbidden): deletion refused')
            return kube(args, *rest, **kwargs)

        with patch.object(manager.runner, 'kube', refuse):
            manager.service(live, now=NOW)
        self.assertEqual(live['items'], [pod])
        live['items'].clear()
        restarted, _ = self.retirement_fixture(b, live, deletions)
        with self.assertRaises(ExecutionPodError) as denied:
            self.ensure_successor(restarted, b, NOW + 60)
        self.assertEqual(denied.exception.code, 'termination_unconfirmed')

    def test_returned_pending_pod_stops_by_generation_after_restart(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        from threading import Thread

        from handler_fixture import Handler

        b, pod, live, deletions, manager = self.pending_retirement()
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        server.runner = manager.runner
        Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        client = HTTPConnection(*server.server_address, timeout=5)
        self.addCleanup(client.close)
        headers = {'Authorization': 'Bearer local-test'}

        def retire(generation):
            body = json.dumps({'pods': [], 'expires_at': int(NOW) + 30,
                               'retire': [{'pod_id': b['pod_id'], 'generation': generation}]})
            client.request('POST', '/v3/task-pods/leases/confirm', body, headers)
            response = client.getresponse()
            self.assertEqual(response.status, 200)
            self.assertTrue(json.load(response)['confirmed'])

        retire(2)
        manager.service(live, now=NOW + 600)
        self.assertFalse(deletions)
        retire(1)
        restarted, _ = self.retirement_fixture(b, live, deletions)
        server.runner = restarted.runner
        restarted.service(live, now=NOW + 610)
        self.assertEqual(deletions, [pod['metadata']['uid']])
        restarted.last_renewals = restarted.renewals(live)
        client.request('GET', '/v3/task-pods/leases', headers=headers)
        response = client.getresponse()
        self.assertEqual(response.status, 200)
        self.assertEqual(json.load(response)['pods'], [
            dict(pod_id=b['pod_id'], generation=1, ready=False, ended='lost', gone=True)])
        retire(1)
        restarted.service(live, now=NOW + 620)
        self.assertEqual(len(deletions), 1)

    def test_a_plain_lost_pod_reports_gone_once_deleted(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='pod_lost')
        row = manager.renewals({'items': []})['pods'][0]
        self.assertEqual(row['ended'], 'lost')
        self.assertTrue(row['gone'])

    def test_a_live_pod_is_not_reported_gone(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='pod_lost')
        pod = live_pod(b)
        row = manager.renewals({'items': [pod]})['pods'][0]
        self.assertNotIn('gone', row)

    def test_a_startup_failed_stop_is_reported_by_name(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b, stopped='startup_failed')
        row = manager.renewals({'items': []})['pods'][0]
        self.assertEqual(row['ended'], 'startup_failed')
        self.assertTrue(row['gone'])

    def test_idle_does_not_restart_pending_or_steal_the_running_deadline(self):
        from execution_pod import ExecutionPodController

        b = binding()
        key = allocation_key(b)
        manager = self.manager()
        folder = self.place(manager, b)
        controller = ExecutionPodController(SimpleNamespace(root=folder / key, binding=b), {})
        manager.controller = lambda _: controller
        controller.touch_space(key, now=NOW)
        pod = live_pod(b, phase='Pending', conditions=[
            {'type': 'PodScheduled', 'status': 'False', 'reason': 'Unschedulable'}])
        controller._get = lambda *_: pod
        stops = []
        controller.stop = lambda space, reason: stops.append((space, reason))
        live = {'items': [pod]}
        for elapsed in range(0, 601, 30):
            manager.service(live, now=NOW + elapsed)
            controller.stop_idle(now=NOW + elapsed)
            self.assertFalse(stops)
            self.assertEqual(manager.renewals(live)['pods'][0]['capacity'], 'unschedulable')
        pod['status'].update(phase='Running', conditions=[])
        for elapsed in (610, 909, 910):
            controller.stop_idle(now=NOW + elapsed)
            manager.service(live, now=NOW + elapsed)
        self.assertEqual(stops, [(key, 'startup_failed')])
        controller._set_admitted_uid(key, pod['metadata']['uid'])
        controller.touch_space(key, now=NOW + 920)
        controller.stop_idle(now=NOW + 1219)
        self.assertEqual(len(stops), 1)
        controller.stop_idle(now=NOW + 1220)
        self.assertEqual(stops[-1], (key, 'pod_idle'))

    def test_pool_guard_and_shrink_before_the_task_bootstrap_clock_starts(self):
        from execution_pod import ExecutionPodController
        from task_layer import EMPTY_MANIFEST
        from unittest.mock import Mock

        b = binding()
        b.update(task_id=None, task_generation=None, layer_id=b['pod_id'], base_manifest=EMPTY_MANIFEST)
        key = allocation_key(b)
        calls = []
        manager = self.manager(kube=lambda args, **kw: calls.append(args) or SimpleNamespace(returncode=0))
        folder = self.place(manager, b)
        journal = folder / key
        journal.mkdir()
        pod = live_pod(b, conditions=[], reservation=policy())
        backend = Mock(root=journal, binding=b)
        backend.kube_json.return_value = pod
        backend.guard_execution_pod.return_value = dict(host_tasks=364, guest_processes=100, swap_bytes=0)
        config = dict(namespace='sandbox', runtime_class='gvisor', resolved_image_source='imageVolume',
                      helper_base_abi='python', helper_image='helper@sha256:' + 'b' * 64)
        controller = ExecutionPodController(backend, config, admitted=True)
        controller._get = lambda kind, name: {'metadata': {'uid': 'node-uid'}} if kind == 'node' else None
        controller._admit_pod = Mock()  # Only helpers have passed the gate.
        controller.stop = Mock()
        manager.controller = lambda _: controller
        settings = dict(scratch_space_id=key, placement=b, image='guest@sha256:' + 'a' * 64,
                        cpu=1, memory_bytes=2 * GiB, capacity_bytes=5 * GiB, docker_enabled=False)
        with patch('task_pods.guard_on_node'), patch('task_pods.cache_action'):
            self.assertEqual(controller.ensure(settings), {'pooled': True})
        backend.guard_execution_pod.assert_called_once_with(pod, settings, 'execution', 'c' * 64, 1)
        live = {'items': [pod]}
        self.assertTrue(manager.renewals(live)['pods'][0]['ready'])
        for elapsed in range(0, 601, 10):
            manager.service(live, now=NOW + elapsed)
        controller.stop.assert_not_called()
        self.assertEqual(json.loads(calls[0][-1])['spec']['resources']['requests'],
                         {'cpu': '100m', 'memory': str(256 * MiB)})
        save(folder / 'placement.json', dict(b, task_id=str(uuid4()), task_generation=1))
        manager.service(live, now=NOW + 610)
        manager.service(live, now=NOW + 909)
        controller.stop.assert_not_called()
        manager.service(live, now=NOW + 910)
        controller.stop.assert_called_once_with(key, reason='startup_failed')

    def test_an_unready_running_pod_is_stopped_after_five_minutes(self):
        b = binding()
        stopped = []
        manager = self.manager()
        folder = self.place(manager, b)
        manager.controller = lambda _: SimpleNamespace(
            backend=SimpleNamespace(root=folder),
            stop=lambda space, reason=None: stopped.append((space, reason)),
        )
        pod = live_pod(b, conditions=[{'type': 'Ready', 'status': 'False'}])
        pod['status']['startTime'] = '2026-12-11T00:00:00Z'
        manager.service({'items': [pod]}, now=NOW)
        self.assertEqual(stopped, [])
        manager.service({'items': [pod]}, now=NOW + 301)
        self.assertEqual(stopped, [(allocation_key(b), 'startup_failed')])

    def test_a_ready_pod_is_never_stopped_for_startup(self):
        b = binding()
        stopped = []
        manager = self.manager()
        folder = self.place(manager, b)
        manager.controller = lambda _: SimpleNamespace(
            backend=SimpleNamespace(root=folder),
            stop=lambda space, reason=None: stopped.append((space, reason)),
        )
        manager.service({'items': [live_pod(b)]}, now=NOW)
        self.assertEqual(stopped, [])

    def test_an_infeasible_resize_is_recorded_once_and_is_not_a_capacity_wait(self):
        b = binding()
        manager = self.manager()
        self.place(manager, b)
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'True'},
            {'type': 'PodResizePending', 'status': 'True', 'reason': 'Infeasible',
             'message': 'Node didn\'t have enough memory'},
        ])
        with patch('task_pods.log.warning') as warning:
            manager.service({'items': [pod]}, now=NOW)
            manager.service({'items': [pod]}, now=NOW + 10)
        self.assertEqual(warning.call_count, 1)
        self.assertNotIn('capacity', manager.renewals({'items': [pod]})['pods'][0])

        manager.service({'items': []}, now=NOW + 20)
        manager.service({'items': []}, now=NOW + 30)
        self.assertFalse(manager.infeasible_seen)

    def test_removal_resets_the_startup_timer(self):
        manager = self.manager()
        b = binding()
        self.place(manager, b)
        manager.service({'items': [live_pod(b, conditions=[])]}, now=NOW)
        manager.service({'items': []}, now=NOW + 10)
        self.assertFalse(manager.unready_seen)

    def test_an_orphan_pod_is_deleted_after_two_minutes_and_counted(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append((arguments, json.loads(kwargs['data'])))
            return SimpleNamespace(returncode=0, stderr=b'')

        manager = self.manager(kube=kube)
        pod = {'metadata': {'name': 'scratch-orphan', 'uid': str(uuid4())},
               'spec': {}, 'status': {'phase': 'Running'}}
        manager.service({'items': [pod]}, now=NOW)
        self.assertEqual(calls, [])
        manager.service({'items': [pod]}, now=NOW + 120)
        self.assertEqual(calls, [(
            ['delete', '--raw', '/api/v1/namespaces/sandbox/pods/scratch-orphan', '-f', '-'],
            {'preconditions': {'uid': pod['metadata']['uid']}},
        )])
        self.assertEqual(manager.orphans_deleted, 1)
        self.assertEqual(manager.capacity_metrics()['orphans_deleted'], 1)

    def test_a_pod_with_a_live_lease_is_not_swept(self):
        calls = []
        manager = self.manager(kube=lambda *a, **k: calls.append(a) or SimpleNamespace(returncode=0))
        b = binding()
        manager.deadlines[(b['pod_id'], b['pod_generation'])] = NOW + 1900
        pod = {'metadata': {'name': scratch_resource_name(allocation_key(b)), 'uid': str(uuid4()),
                            'annotations': {'aidash.run/task-placement': json.dumps(b)}},
               'spec': {}, 'status': {'phase': 'Running'}}
        for elapsed in (0, 121, 1901, 2020):
            manager.service({'items': [pod]}, now=NOW + elapsed)
            self.assertEqual(calls, [])
        pod['metadata']['uid'] = str(uuid4())
        manager.service({'items': [pod]}, now=NOW + 2021)
        self.assertEqual(calls, [])
        manager.deadlines[(b['pod_id'], 2)] = NOW + 3000
        manager.service({'items': [pod]}, now=NOW + 2141)
        self.assertEqual(len(calls), 1)

    def test_missing_annotation_and_unreadable_marker_do_not_cancel_ownership(self):
        calls = []
        manager = self.manager(kube=lambda *a, **kw: calls.append(a) or SimpleNamespace(returncode=0))
        b = binding()
        protected = live_pod(b)
        protected['metadata'].pop('annotations')
        manager.deadlines[(b['pod_id'], 1)] = NOW + 1900
        other = binding()
        folder = self.place(manager, other)
        (folder / 'placement.json').write_text('{')
        healthy = binding()
        self.place(manager, healthy)
        live = {'items': [protected, live_pod(other), live_pod(healthy)]}
        self.assertEqual([row['pod_id'] for row in manager.renewals(live)['pods']], [healthy['pod_id']])
        manager.service(live, now=NOW)
        manager.service(live, now=NOW + 121)
        self.assertFalse(calls)

    def test_orphan_sweep_rechecks_marker_and_lease_under_the_placement_lock(self):
        from contextlib import contextmanager

        b = binding()
        pod = live_pod(b)
        calls = []
        manager = self.manager(kube=lambda *a, **k: calls.append(a))
        manager.service({'items': [pod]}, now=NOW)

        @contextmanager
        def concurrent_placement():
            self.place(manager, b)
            yield

        manager.locks[b['pod_id']] = concurrent_placement()
        manager.service({'items': [pod]}, now=NOW + 121)
        self.assertEqual(calls, [])

    def test_resize_patches_both_requests_once(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(returncode=0, stderr=b'')

        b = binding()
        manager = self.manager(kube=kube, usage=lambda *a: {
            'memory_current_bytes': 450 * MiB, 'memory_peak_bytes': 450 * MiB,
            'memory_limit_bytes': 2 * GiB, 'cpu_usage_usec': 0, 'sampled_at': NOW})
        pod = live_pod(b, reservation=policy())
        manager._resize(pod, b, NOW)
        self.assertEqual(len(calls), 1)
        command = calls[0]
        self.assertEqual(command[:4], ['patch', 'pod', scratch_resource_name(allocation_key(b)),
                                       '--subresource', 'resize'][:4])
        patch = json.loads(command[command.index('-p') + 1])
        self.assertEqual(patch['spec']['resources']['requests'],
                         {'cpu': '250m', 'memory': str(768 * MiB)})

    def test_a_refused_resize_is_not_retried_every_tick(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(
                returncode=1, stderr=b'node didn\'t have enough allocatable resources')

        b = binding()
        manager = self.manager(kube=kube, usage=lambda *a: {
            'memory_current_bytes': 450 * MiB, 'memory_peak_bytes': 450 * MiB,
            'memory_limit_bytes': 2 * GiB, 'cpu_usage_usec': 0, 'sampled_at': NOW})
        pod = live_pod(b, reservation=policy())
        manager._resize(pod, b, NOW)
        manager._resize(pod, b, NOW + 10)
        self.assertEqual(len(calls), 1)

    def test_an_allocatable_refusal_blocks_larger_grows_for_the_resource(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(returncode=1, stderr=(
                b"node didn't have enough allocatable resources: memory, requested: "
                b"42949672960, allocatable: 33670979584"))

        b = binding()
        used = [450 * MiB]
        manager = self.manager(kube=kube, usage=lambda *a: {
            'memory_current_bytes': used[0], 'memory_peak_bytes': used[0],
            'memory_limit_bytes': 2 * GiB, 'cpu_usage_usec': 0, 'sampled_at': NOW})
        pod = live_pod(b, reservation=policy())
        manager._resize(pod, b, NOW)
        used[0] = 600 * MiB
        manager._resize(pod, b, NOW + 10)
        used[0] = 700 * MiB
        manager._resize(pod, b, NOW + 20)
        self.assertEqual(len(calls), 1)
        manager._resize(pod, b, NOW + 301)
        self.assertEqual(len(calls), 2)

    def test_a_pod_recreated_under_the_same_key_does_not_inherit_samples(self):
        b = binding()
        manager = self.manager()
        key = (b['pod_id'], b['pod_generation'])
        pod = live_pod(b, reservation=policy())
        manager._resize(pod, b, NOW)
        self.assertEqual(len(manager.reservation_samples[key].rows), 1)
        manager.reservation_state[key] = {'last_shrink_at': NOW}
        manager._resize(pod, b, NOW + 10)
        self.assertEqual(len(manager.reservation_samples[key].rows), 2)
        replacement = live_pod(b, reservation=policy())
        manager._resize(replacement, b, NOW + 20)
        self.assertEqual(len(manager.reservation_samples[key].rows), 1)
        self.assertNotIn('last_shrink_at', manager.reservation_state[key])

    def test_an_orphan_that_disappears_is_forgotten(self):
        manager = self.manager()
        pod = {'metadata': {'name': 'scratch-orphan', 'uid': str(uuid4())},
               'spec': {}, 'status': {'phase': 'Running'}}
        manager.service({'items': [pod]}, now=NOW)
        self.assertIn('scratch-orphan', manager.orphan_seen)
        manager.service({'items': []}, now=NOW + 10)
        self.assertNotIn('scratch-orphan', manager.orphan_seen)

    def test_the_controller_table_survives_concurrent_controller_and_forget(self):
        import threading

        manager = self.manager()
        manager.runner.execution_pods.admitted = None
        built = []

        class Backend:
            def __init__(self, runner, binding, root):
                self.binding = binding

        class Controller:
            def __init__(self, backend, config, admitted=None):
                built.append(backend)
                self.backend = backend

        b = binding()
        with patch('task_pods.TaskBackend', Backend), patch(
                'execution_pod.ExecutionPodController', Controller):
            def work():
                for _ in range(200):
                    manager.controller(b)
                    manager.forget(b)

            threads = [threading.Thread(target=work) for _ in range(4)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()
        self.assertEqual(manager.controllers, {})

    def test_a_shrink_records_its_cooldown(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(returncode=0, stderr=b'')

        b = binding()
        manager = self.manager(kube=kube, usage=lambda *a: {
            'memory_current_bytes': 100 * MiB, 'memory_peak_bytes': 100 * MiB,
            'memory_limit_bytes': 2 * GiB, 'cpu_usage_usec': 0, 'sampled_at': NOW})
        from task_pod_reservation import ReservationSamples

        samples = ReservationSamples()
        for index in range(61):
            samples.add(NOW - 600 + index * 10, 100 * MiB, 0)
        manager.reservation_samples[(b['pod_id'], b['pod_generation'])] = samples
        pod = live_pod(b, reservation=policy())
        manager._resize(pod, b, NOW)
        self.assertEqual(len(calls), 1)
        state = json.loads((manager.root / b['pod_id'] / allocation_key(b) /
                            'reservation.json').read_bytes())
        self.assertEqual(state['last_shrink_at'], NOW)


if __name__ == '__main__':
    unittest.main()
