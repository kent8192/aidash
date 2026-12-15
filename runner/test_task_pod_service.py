"""Task Pod snapshot rows, end reports and the per-tick reservation service (#1503, #1731)."""

import json
import unittest
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from control import scratch_resource_name
from task_pod_watch import layer_labels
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
            'labels': layer_labels(b),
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
            command=['kubectl'],
            environment={},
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
        runner.task_pods = TaskPods(runner)
        return runner.task_pods

    @staticmethod
    def report(manager, *pods):
        """What the server's next poll reads after the watch listed these Pods."""
        manager.watch.replace('pods', list(pods))
        for kind in ('volumes', 'nodes'):
            if kind not in manager.watch.listed_at:
                manager.watch.replace(kind, [])
        return manager.observations(manager.watch.boot, 0)

    @staticmethod
    def ends(manager):
        return [(item['uid'], item['reason']) for item in
                manager.observations(manager.watch.boot, 0)['observations'] if item['kind'] == 'pod_gone']

    def test_snapshot_reports_the_pod_level_reservation_and_capacity_wait(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'False'},
            {'type': 'PodScheduled', 'status': 'False', 'reason': 'Unschedulable'},
        ])
        rows = self.report(manager, pod)['snapshot']['pods']
        self.assertEqual(rows, [{
            'pod_id': b['pod_id'], 'task_layer_id': b['layer_id'], 'pod_generation': 1, 'task_generation': 1,
            'uid': pod['metadata']['uid'], 'node': 'node', 'ready': False, 'claim_uid': None,
            'reservation': {'cpu_millis': 250, 'memory_bytes': 512 * MiB},
            'capacity': 'unschedulable',
        }])

    def test_a_deferred_resize_is_a_capacity_wait(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'True'},
            {'type': 'PodResizePending', 'status': 'True', 'reason': 'Deferred'},
        ])
        row = self.report(manager, pod)['snapshot']['pods'][0]
        self.assertEqual(row['capacity'], 'resize_deferred')
        self.assertTrue(row['ready'])

    def test_an_oom_end_is_reported_once_with_its_reason(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b, phase='Failed')
        pod['status']['containerStatuses'][0]['state'] = {'terminated': {'reason': 'OOMKilled'}}
        report = self.report(manager, pod)
        # The Runner reports the reason; the server decides the state (ADR 0217).
        self.assertEqual(report['snapshot']['pods'], [])
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'oom')])
        manager.watch.apply('pods', 'MODIFIED', pod)
        manager.watch.apply('pods', 'DELETED', pod)
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'oom')])

    def test_a_runner_oom_stop_is_reported_as_oom(self):
        from task_pods import TaskBackend

        b = binding()
        manager = self.manager()
        pod = live_pod(b)
        self.report(manager, pod)
        # The controller announces its own stops before it deletes the Pod.
        TaskBackend(manager.runner, b, self.root / 'journal').stopping(allocation_key(b), 'pod_oom')
        manager.watch.apply('pods', 'DELETED', pod)
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'oom')])

    def test_an_eviction_is_reported_as_evicted_even_when_first_seen_deleted(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b)
        self.report(manager, pod)
        evicted = live_pod(b, phase='Failed')
        evicted['metadata'] = pod['metadata']
        evicted['status']['reason'] = 'Evicted'
        manager.watch.apply('pods', 'DELETED', evicted)
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'evicted')])
        self.assertEqual(self.report(manager)['snapshot']['pods'], [])
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'evicted')])

    def test_kubelet_eviction_survives_external_deletion_and_runner_restart(self):
        for cause, reason in (('Evicted', 'evicted'), ('OOMKilled', 'oom')):
            with self.subTest(cause=cause):
                b = binding()
                manager = self.manager()
                pod = live_pod(b, phase='Failed', container_state={'terminated': {'reason': cause}})
                if cause == 'Evicted':
                    pod['status']['reason'] = cause
                self.report(manager, pod)
                self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], reason)])
                # A restart while the Pod object exists reports its end again, once.
                restarted = self.manager()
                for _ in range(2):
                    self.report(restarted, pod)
                    self.assertEqual(self.ends(restarted), [(pod['metadata']['uid'], reason)])
                # After an external deletion a restarted Runner knows nothing of it; the server
                # derives the end from the complete snapshot that no longer lists it (contract).
                restarted = self.manager()
                report = self.report(restarted)
                self.assertTrue(report['complete'])
                self.assertEqual(report['snapshot']['pods'], [])
                self.assertEqual(self.ends(restarted), [])

    def test_a_plain_lost_pod_reports_gone_once_deleted(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b)
        self.report(manager, pod)
        manager.watch.apply('pods', 'DELETED', pod)
        manager.watch.apply('pods', 'DELETED', pod)
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'lost')])

    def test_a_live_pod_is_not_reported_gone(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b)
        report = self.report(manager, pod)
        self.assertEqual([row['uid'] for row in report['snapshot']['pods']], [pod['metadata']['uid']])
        self.assertEqual(self.ends(manager), [])

    def test_a_startup_failed_stop_is_reported_as_lost(self):
        from task_pods import TaskBackend

        b = binding()
        manager = self.manager()
        pod = live_pod(b, conditions=[{'type': 'Ready', 'status': 'False'}])
        self.report(manager, pod)
        manager.controller = lambda row: SimpleNamespace(
            stop=lambda space, reason=None: TaskBackend(manager.runner, row, self.root / 'journal').stopping(
                space, reason))
        manager.service({'items': [pod]}, now=NOW)
        manager.service({'items': [pod]}, now=NOW + 301)
        manager.watch.apply('pods', 'DELETED', pod)
        # The reason names what happened to the Pod, never a state.
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'lost')])

    def test_idle_does_not_restart_pending_or_steal_the_running_deadline(self):
        from execution_pod import ExecutionPodController

        b = binding()
        key = allocation_key(b)
        manager = self.manager()
        controller = ExecutionPodController(SimpleNamespace(root=self.root / key, binding=b), {})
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
            self.assertEqual(self.report(manager, pod)['snapshot']['pods'][0]['capacity'], 'unschedulable')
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
        journal = self.root / key
        journal.mkdir()
        pod = live_pod(b, conditions=[], reservation=policy())
        backend = Mock(root=journal, binding=b)
        backend.kube_json.return_value = pod
        backend.guard_execution_pod.return_value = dict(host_tasks=364, guest_processes=100, swap_bytes=0)
        config = dict(namespace='sandbox', runtime_class='gvisor', resolved_image_source='imageVolume',
                      helper_image='helper@sha256:' + 'b' * 64)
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
        # A Warm Pod is ready once its node cache and guard checked out: ensure marks the incarnation.
        ready = ['annotate', 'pod', pod['metadata']['name'], 'aidash.run/pool-ready=' + pod['metadata']['uid'],
                 '--overwrite']
        self.assertIn(ready, [call.args[0] for call in backend.kube.call_args_list])
        pod['metadata']['annotations']['aidash.run/pool-ready'] = pod['metadata']['uid']
        self.assertTrue(self.report(manager, pod)['snapshot']['pods'][0]['ready'])
        for elapsed in range(0, 601, 10):
            manager.service(live, now=NOW + elapsed)
        controller.stop.assert_not_called()
        self.assertEqual(json.loads(calls[0][-1])['spec']['resources']['requests'],
                         {'cpu': '100m', 'memory': str(256 * MiB)})
        # A Task claims the Warm Pod: its placement annotation now names the Task.
        pod['metadata']['annotations']['aidash.run/task-placement'] = json.dumps(
            dict(b, task_id=str(uuid4()), task_generation=1))
        manager.service(live, now=NOW + 610)
        manager.service(live, now=NOW + 909)
        controller.stop.assert_not_called()
        manager.service(live, now=NOW + 910)
        controller.stop.assert_called_once_with(key, reason='startup_failed')

    def test_an_unready_running_pod_is_stopped_after_five_minutes(self):
        b = binding()
        stopped = []
        manager = self.manager()
        manager.controller = lambda _: SimpleNamespace(
            backend=SimpleNamespace(root=self.root),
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
        manager.controller = lambda _: SimpleNamespace(
            backend=SimpleNamespace(root=self.root),
            stop=lambda space, reason=None: stopped.append((space, reason)),
        )
        manager.service({'items': [live_pod(b)]}, now=NOW)
        self.assertEqual(stopped, [])

    def test_an_infeasible_resize_is_recorded_once_and_is_not_a_capacity_wait(self):
        b = binding()
        manager = self.manager()
        pod = live_pod(b, conditions=[
            {'type': 'Ready', 'status': 'True'},
            {'type': 'PodResizePending', 'status': 'True', 'reason': 'Infeasible',
             'message': 'Node didn\'t have enough memory'},
        ])
        with patch('task_pods.log.warning') as warning:
            manager.service({'items': [pod]}, now=NOW)
            manager.service({'items': [pod]}, now=NOW + 10)
        self.assertEqual(warning.call_count, 1)
        self.assertIsNone(self.report(manager, pod)['snapshot']['pods'][0]['capacity'])

        manager.service({'items': []}, now=NOW + 20)
        manager.service({'items': []}, now=NOW + 30)
        self.assertFalse(manager.infeasible_seen)

    def test_removal_resets_the_startup_timer(self):
        manager = self.manager()
        b = binding()
        manager.service({'items': [live_pod(b, conditions=[])]}, now=NOW)
        manager.service({'items': []}, now=NOW + 10)
        self.assertFalse(manager.unready_seen)

    def test_an_orphan_pod_is_reported_and_never_deleted(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(returncode=0, stderr=b'')

        manager = self.manager(kube=kube)
        b = binding()
        pod = live_pod(b)
        pod['metadata']['labels'] = {'aidash.run/task-layer': b['layer_id']}
        report = self.report(manager, pod)
        self.assertEqual(report['snapshot']['pods'], [])
        orphans = [item for item in report['observations'] if item['kind'] == 'orphan_observed']
        self.assertEqual([(item['orphan'], item['name']) for item in orphans],
                         [('pod', pod['metadata']['name'])])
        # The server decides what to do with it; the Runner deletes nothing on its own (#1731).
        manager.service({'items': [pod]}, now=NOW)
        manager.service({'items': [pod]}, now=NOW + 120)
        self.report(manager, pod)
        self.assertEqual(calls, [])
        self.assertEqual(len([item for item in manager.observations(manager.watch.boot, 0)['observations']
                              if item['kind'] == 'orphan_observed']), 1)
        self.assertEqual(manager.capacity_metrics()['orphans_deleted'], 0)

    def test_missing_annotation_does_not_cancel_ownership(self):
        calls = []
        manager = self.manager(kube=lambda *a, **kw: calls.append(a) or SimpleNamespace(returncode=0))
        b = binding()
        protected = live_pod(b)
        protected['metadata'].pop('annotations')
        healthy = binding()
        live = {'items': [protected, live_pod(healthy)]}
        # Labels name the row; a Pod without its placement annotation is still reported.
        rows = self.report(manager, *live['items'])['snapshot']['pods']
        self.assertEqual(sorted(row['pod_id'] for row in rows), sorted([b['pod_id'], healthy['pod_id']]))
        manager.service(live, now=NOW)
        manager.service(live, now=NOW + 121)
        self.assertFalse(calls)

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
        self.assertIsNone(manager.reservation_state[key].get('last_shrink_at'))

    def test_an_orphan_that_disappears_is_forgotten(self):
        manager = self.manager()
        pod = {'metadata': {'name': 'scratch-orphan', 'uid': str(uuid4()),
                            'labels': {'aidash.run/task-layer': str(uuid4())}},
               'spec': {}, 'status': {'phase': 'Running'}}
        self.report(manager, pod)
        self.assertIn(pod['metadata']['uid'], manager.watch.orphans)
        self.report(manager)
        self.assertNotIn(pod['metadata']['uid'], manager.watch.orphans)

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
        # The cooldown is an annotation on the Pod it applies to, never a journal file (#1731).
        name = scratch_resource_name(allocation_key(b))
        self.assertEqual(calls[1], ['annotate', 'pod', name, 'aidash.run/last-shrink-at=%s' % NOW, '--overwrite'])
        self.assertEqual(len(calls), 2)
        self.assertFalse(any(path.is_file() for path in self.root.rglob('*')))
        # A restarted Runner reads it back from the Pod.
        pod['metadata']['annotations']['aidash.run/last-shrink-at'] = str(NOW)
        restarted = self.manager(kube=kube)
        self.assertEqual(restarted._last_shrink(pod), NOW)

    def _pod_lifecycle_cluster(self):
        from task_pod_fixtures import FakeKube
        from task_pods import TaskPods

        cluster = FakeKube(self.root)
        cluster.task_pods = TaskPods(cluster)
        return cluster, cluster.task_pods

    def test_eviction_before_guard_registration_deletes_via_delete_pod(self):
        b = binding()
        cluster, manager = self._pod_lifecycle_cluster()
        pod = cluster.put('pods', {
            'metadata': {
                'name': scratch_resource_name(allocation_key(b)),
                'uid': str(uuid4()),
                'labels': layer_labels(b),
                'annotations': {'aidash.run/task-placement': json.dumps(b, sort_keys=True)},
            },
            'spec': {'nodeName': 'node-a'},
            'status': {'phase': 'Failed', 'reason': 'Evicted', 'initContainerStatuses': [], 'containerStatuses': []},
        })
        manager.watch.replace('pods', [pod])
        result = manager.request(b['task_id'], '/v2/pods/delete', {'placement': b}, None)
        self.assertEqual(result, {'deleted': True})
        self.assertNotIn(pod['metadata']['name'], cluster.pods)
        self.assertIn((b['pod_id'], b['pod_generation']), manager.watch.ended)
        manager.watch.apply('pods', 'DELETED', pod)
        self.assertEqual(self.ends(manager), [(pod['metadata']['uid'], 'evicted')])

    def test_unguarded_eviction_with_execution_evidence_stays_fenced_on_delete_pod(self):
        from execution_pod import ExecutionPodError

        cases = (
            ('containerStatuses', {'name': 'execution', 'lastState': {'terminated': {'exitCode': 1}}}),
            ('initContainerStatuses', {'name': 'image-root', 'state': {'running': {}}}),
            ('initContainerStatuses', {'name': 'helpers', 'state': {'terminated': {'exitCode': 0}}}),
        )
        for field, container in cases:
            with self.subTest(field=field, container=container):
                b = binding()
                cluster, manager = self._pod_lifecycle_cluster()
                pod = cluster.put('pods', {
                    'metadata': {
                        'name': scratch_resource_name(allocation_key(b)),
                        'uid': str(uuid4()),
                        'labels': layer_labels(b),
                        'annotations': {'aidash.run/task-placement': json.dumps(b, sort_keys=True)},
                    },
                    'spec': {'nodeName': 'node-a'},
                    'status': {'phase': 'Failed', 'reason': 'Evicted', field: [container]},
                })
                with self.assertRaises(ExecutionPodError) as refused:
                    manager.request(b['task_id'], '/v2/pods/delete', {'placement': b}, None)
                self.assertEqual(refused.exception.code, 'termination_unconfirmed')
                self.assertIn(pod['metadata']['name'], cluster.pods)
                self.assertNotIn((b['pod_id'], b['pod_generation']), manager.watch.ended)

    def test_absent_pod_stop_settles_owed_guard_proof_after_outage_and_restart(self):
        from execution_pod import ExecutionPodError
        from runner_journal import save
        from task_pods import TaskPods

        b = binding()
        key = allocation_key(b)
        name = scratch_resource_name(key)
        pod_uid = str(uuid4())
        cluster, manager = self._pod_lifecycle_cluster()
        state_path = manager.root / b['pod_id'] / key / 'execution-v2-spaces' / (name + '.json')
        state_path.parent.mkdir(parents=True, exist_ok=True)
        save(state_path, {
            'scratch_space_id': key,
            'guard': {'cluster_node': 'node-a', 'node_uid': 'node-uid', 'pod_uid': pod_uid, 'terminated': False},
        })

        cluster.terminate_execution_pod = lambda _guard: {'termination_confirmed': False}
        with self.assertRaises(ExecutionPodError) as outage:
            manager.request(b['task_id'], '/v2/pods/delete', {'placement': b}, None)
        self.assertEqual(outage.exception.code, 'termination_unconfirmed')
        self.assertNotIn((b['pod_id'], b['pod_generation']), manager.watch.ended)

        # Simulate Runner restart while guard recovers; Pod object is still absent.
        restarted = TaskPods(cluster)
        cluster.task_pods = restarted
        cluster.terminate_execution_pod = lambda guard: {'termination_confirmed': guard['pod_uid'] == pod_uid}
        self.assertEqual(restarted.request(b['task_id'], '/v2/pods/delete', {'placement': b}, None), {'gone': True})
        self.assertIn((b['pod_id'], b['pod_generation']), restarted.watch.ended)
        events = restarted.observations(restarted.watch.boot, 0)['observations']
        self.assertEqual(
            [(e['kind'], e['uid'], e['pod_generation'], e['task_layer_id']) for e in events],
            [('termination_confirmed', pod_uid, 1, b['layer_id'])],
        )

    def test_pod_watch_end_reasons_readiness_labels_and_stale_versions(self):
        from task_pod_watch import POOL_READY
        from task_pods import TaskBackend

        b = binding()
        warm = dict(binding(), task_id=None, task_generation=None)
        warm['layer_id'] = warm['pod_id']
        manager = self.manager()
        # 1. TaskBackend.stopping('pod_evicted') -> pod_gone(reason='evicted') on DELETED.
        evicted_pod = live_pod(b)
        self.report(manager, evicted_pod)
        TaskBackend(manager.runner, b, self.root / 'journal').stopping(allocation_key(b), 'pod_evicted')
        manager.watch.apply('pods', 'DELETED', evicted_pod)
        self.assertEqual(self.ends(manager), [(evicted_pod['metadata']['uid'], 'evicted')])

        # 2. initContainerStatuses OOMKilled reports 'evicted' (only execution OOM is 'oom').
        init_oom = live_pod(binding(), phase='Failed')
        init_oom['status']['initContainerStatuses'] = [
            {'name': 'image-root', 'state': {'terminated': {'reason': 'OOMKilled'}}}
        ]
        init_oom['status']['containerStatuses'] = []
        self.report(manager, init_oom)
        self.assertEqual(self.ends(manager)[-1], (init_oom['metadata']['uid'], 'evicted'))

        # 3. deletionTimestamp clears ready on both Ready Task Pods and POOL_READY Warm Pods.
        deleting_task = live_pod(binding())
        deleting_task['metadata']['deletionTimestamp'] = '2026-12-15T00:00:00Z'
        deleting_warm = live_pod(warm)
        deleting_warm['metadata']['annotations'][POOL_READY] = deleting_warm['metadata']['uid']
        deleting_warm['metadata']['deletionTimestamp'] = '2026-12-15T00:00:00Z'
        rows = self.report(manager, deleting_task, deleting_warm)['snapshot']['pods']
        self.assertEqual([(r['pod_id'], r['ready']) for r in sorted(rows, key=lambda x: x['pod_id'])],
                         sorted([(deleting_task['metadata']['labels']['aidash.run/pod'], False),
                                 (warm['pod_id'], False)]))

        # 4. Malformed labels report orphan_observed once and exclude Pod from snapshot.
        malformed = live_pod(binding())
        malformed['metadata']['labels']['aidash.run/task-generation'] = '0'
        report = self.report(manager, malformed)
        self.assertEqual(report['snapshot']['pods'], [])
        orphans = [e for e in report['observations'] if e['kind'] == 'orphan_observed']
        self.assertEqual([(e['orphan'], e['name']) for e in orphans], [('pod', malformed['metadata']['name'])])

        # 5. Stale resourceVersion watch event is ignored.
        claim = {
            'metadata': {'name': 'task-layer-' + b['layer_id'], 'uid': str(uuid4()), 'resourceVersion': '10',
                         'labels': layer_labels(b)},
            'status': {'phase': 'Bound', 'capacity': {'storage': str(2 * GiB)}},
        }
        manager.watch.replace('volumes', [claim])
        stale = json.loads(json.dumps(claim))
        stale['metadata']['resourceVersion'] = '9'
        stale['status']['capacity']['storage'] = str(4 * GiB)
        manager.watch.apply('volumes', 'MODIFIED', stale)
        self.assertFalse(any(e['kind'] == 'volume_resized'
                             for e in manager.observations(manager.watch.boot, 0)['observations']))


