"""Task Pod renewal fields and the per-tick reservation service (#1503)."""

import json
import time
import unittest
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from control import scratch_resource_name
from runner_journal import save
from task_pods import TaskPods, allocation_key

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
            execution_pods=SimpleNamespace(config={}, capacity_metrics=lambda: {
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
        # One row per incarnation: the Failed-Pod loop and stopped.json agree.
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

    def test_an_orphan_pod_is_deleted_after_two_minutes_and_counted(self):
        calls = []

        def kube(arguments, **kwargs):
            calls.append(arguments)
            return SimpleNamespace(returncode=0, stderr=b'')

        manager = self.manager(kube=kube)
        pod = {'metadata': {'name': 'scratch-orphan', 'uid': str(uuid4())},
               'spec': {}, 'status': {'phase': 'Running'}}
        manager.service({'items': [pod]}, now=NOW)
        self.assertEqual(calls, [])
        manager.service({'items': [pod]}, now=NOW + 120)
        self.assertEqual(calls, [['delete', 'pod', 'scratch-orphan', '--ignore-not-found', '--wait=false']])
        self.assertEqual(manager.orphans_deleted, 1)
        self.assertEqual(manager.capacity_metrics()['orphans_deleted'], 1)

    def test_a_pod_with_a_live_lease_is_not_swept(self):
        calls = []
        manager = self.manager(kube=lambda *a, **k: calls.append(a) or SimpleNamespace(returncode=0))
        b = binding()
        manager.deadlines[(b['pod_id'], b['pod_generation'])] = NOW + 60
        pod = {'metadata': {'name': scratch_resource_name(allocation_key(b)), 'uid': str(uuid4()),
                            'annotations': {'aidash.run/task-placement': json.dumps(b)}},
               'spec': {}, 'status': {'phase': 'Running'}}
        manager.service({'items': [pod]}, now=NOW + 600)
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
