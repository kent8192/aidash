import base64
from contextlib import nullcontext, redirect_stderr
import hashlib
import io
import json
import time
from pathlib import Path
from types import SimpleNamespace
from uuid import uuid4

from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from base_transfer import receive
from node_cache import NodeCache
from task_pod_fixtures import FakeKube
from task_pods import TaskPods, allocation_key, placement, select_image_source


def sha(data):
    return hashlib.sha256(data).hexdigest()


def binding():
    return dict(
        pod_id=str(uuid4()),
        pod_generation=1,
        task_id=str(uuid4()),
        task_generation=1,
        layer_id=str(uuid4()),
        scratch_space_id=str(uuid4()),
        base_manifest=sha(b'{}'),
        manifest_bytes=2,
    )


class TaskPodTests(TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)

    def replace(self, target, value):
        mock = patch(target, value)
        mock.start()
        self.addCleanup(mock.stop)

    def test_cache_reuses_image_across_spaces_and_evicts_only_after_last_pin(self):
        root = self.root / 'cache'
        pods = self.root / 'pods'
        pods.mkdir()
        cache = NodeCache(root, 64, pods)
        calls = []

        def run(argv, **_):
            if 'cp' in argv:
                calls.append(argv)
                (Path(argv[-1]) / 'shell').write_bytes(b'image')
            return SimpleNamespace(returncode=1 if 'mountpoint' in argv else 0)

        self.replace('node_cache.subprocess.run', run)
        self.replace('node_cache.allocated_bytes', lambda path, *args: 32)
        first = cache.image('one.test/image@sha256:' + sha(b'image'), set())
        again = cache.image('other.test/guest@sha256:' + sha(b'image'), set())
        assert again.stat().st_ino == first.stat().st_ino
        assert len(calls) == 1
        pins = root / 'pins'
        pins.mkdir()
        users = [str(uuid4()), str(uuid4())]
        for uid in users:
            (pods / uid).mkdir()
            (pins / (uid + '.json')).write_text(json.dumps([str(first.relative_to(root))]))
        data = json.dumps({'dir/file': sha(b'content')}).encode()

        def base():
            return cache.space(
                str(uuid4()), sha(data), data, lambda _: nullcontext(io.BytesIO(b'content')), set()
            )

        older = base()
        (pods / users[0]).rmdir()
        newer = base()
        assert first.is_dir() and not older.exists()
        assert (newer / 'work/dir/file').read_bytes() == b'content'
        (pods / users[1]).rmdir()
        base()
        assert not first.exists()

    def test_sweep_recovers_an_interrupted_publication_and_reserves_physical_space(self):
        cache = NodeCache(self.root, 1 << 30)
        relative = 'images/' + sha(b'image') + '/rootfs'
        entry = cache.install(
            relative, lambda target: (target / 'content').write_bytes(b'x' * 8192), set()
        )
        marker = next((self.root / 'metadata').glob('*.json'))
        marker.rename(self.root / '.install.json')
        for abandoned in ('.evicted', '.installing'):
            (self.root / abandoned).mkdir()
        with cache.lock():
            self.assertTrue(marker.is_file())
            self.assertFalse((self.root / '.evicted').exists())
            self.assertFalse((self.root / '.installing').exists())
            with patch(
                'node_cache.os.statvfs', return_value=SimpleNamespace(f_bavail=0, f_frsize=4096)
            ):
                from node_cache import CacheFull

                with self.assertRaises(CacheFull):
                    cache.reserve(0, {relative}, free_bytes=1)
                cache.reserve(0, set(), free_bytes=1)
        self.assertFalse(entry.exists())

    def test_bad_content_never_publishes(self):
        cache = NodeCache(self.root, 16 << 20)
        for name in ('ok', '../outside'):
            data = json.dumps({name: sha(b'expected')}).encode()
            with self.assertRaises(ValueError):
                cache.space(
                    str(uuid4()),
                    sha(data),
                    data,
                    lambda _: nullcontext(io.BytesIO(b'wrong')),
                    set(),
                )
        assert not list((self.root / 'metadata').glob('*.json'))

    def test_prune_chunk_retries_and_verifies_before_publication(self):
        data = b'new file'
        request = dict(
            digest=sha(data), offset=0, complete=False, data=base64.b64encode(data).decode()
        )
        for _ in range(2):
            assert receive(self.root, '/v2/layer/prune-chunk', request)
        assert not (self.root / sha(data)).exists()
        assert receive(
            self.root,
            '/v2/layer/prune-chunk',
            dict(request, offset=len(data), complete=True, data=''),
        )
        assert (self.root / sha(data)).read_bytes() == data

    def test_staging_is_one_folder_per_space(self):
        pods = TaskPods(SimpleNamespace(root=self.root))
        first, second = binding(), binding()
        second['scratch_space_id'] = first['scratch_space_id']
        second['base_manifest'] = sha(b'other')
        assert pods.staging(first) == pods.staging(second)
        assert pods.staging(first) == self.root / 'task-pods' / 'base-transfer' / first['scratch_space_id']

    def test_startup_source_requires_real_mount(self):
        for setting, phase, expected in (
            ('auto', 'Succeeded', 'imageVolume'),
            ('auto', 'Failed', 'nodeCache'),
            ('imageVolume', 'Succeeded', 'imageVolume'),
            ('nodeCache', None, 'nodeCache'),
        ):
            with self.subTest(setting=setting, phase=phase):
                self.check_probe(setting, phase, expected)

    def check_probe(self, setting, phase, expected):
        class Probe:
            created = False
            deleted = False

            def kube(self, args, data=None, **_):
                if args[0] == 'create':
                    spec = json.loads(data)['spec']
                    assert spec['containers'][0]['volumeMounts'][0]['readOnly']
                    assert '/proc/self/mountinfo' in spec['containers'][0]['command'][-1]
                    self.created = True
                else:
                    self.deleted = True
                return SimpleNamespace(returncode=0)

            def kube_json(self, _):
                return {'status': {'phase': phase}}

        runner = Probe()
        config = dict(helper_base_abi='python', image_source=setting, helper_image='helper', runtime_class='runsc')
        assert select_image_source(runner, config) == expected
        assert runner.created == runner.deleted == bool(phase)
        if phase == 'Failed':
            with self.assertRaises(RuntimeError):
                select_image_source(runner, dict(config, image_source='imageVolume'))

    def test_controller_refuses_stale_task_and_pod_before_dispatch(self):
        from execution_pod import ExecutionPodError

        cluster = FakeKube(self.root)
        stopped, sent = [], []
        manager = TaskPods(cluster)
        manager.controller = cluster.stopping_controller(stopped)
        ensure = cluster.ensure_dispatch(sent)

        def send(row, path='/v2/pods/ensure', on=manager):
            return on.request(row['task_id'], path,
                              {'placement': row, 'lease_expires_at': int(time.time()) + 30}, ensure)

        task = binding()
        send(task)
        changed = dict(task, pod_generation=2, task_generation=2)
        send(changed)
        # One writer per Layer: the older generation's Pod stops before the newer one is ensured.
        self.assertEqual(stopped, [(allocation_key(task), 'stopped')])
        self.assertEqual(list(cluster.pods), [cluster.pod_name(changed)])
        for bad in (dict(changed, task_generation=1), dict(changed, scratch_space_id=str(uuid4()))):
            with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
                send(bad, '/v2/commands/submit')
        with self.assertRaisesRegex(ExecutionPodError, 'waiting for a new server generation'):
            send(task, '/v2/commands/submit')
        with self.assertRaisesRegex(ExecutionPodError, 'requires a new generation'):
            send(task)
        # After a restart the newer generation's labels still refuse a late ensure of the older one.
        with self.assertRaisesRegex(ExecutionPodError, 'placement has changed') as late:
            send(task, on=TaskPods(cluster))
        self.assertEqual(late.exception.detail['reason'], 'placement_not_successor')
        self.assertEqual([path for path, _ in sent], ['/v2/pods/ensure'] * 2)
        self.assertEqual(stopped, [(allocation_key(task), 'stopped')])
        self.assertEqual(cluster.files(), [])
        with self.assertRaises(ValueError):
            placement(changed, str(uuid4()))

    def test_expand_layer_preserves_claim_and_generation(self):
        from execution_pod import ExecutionPodError
        from unittest.mock import Mock

        cluster = FakeKube(self.root)
        original = dict(binding(), capacity=dict(cpu_millis=1000, memory_bytes=2 << 30, storage_bytes=1 << 30))
        grown = dict(original, capacity=dict(original['capacity'], storage_bytes=2 << 30))
        controller = Mock(backend=SimpleNamespace(root=self.root / 'controller'))
        sent = []
        ensure = cluster.ensure_dispatch(sent)

        def send(value, path='/v2/pods/ensure', lease=25):
            # A new Runner object for every call: Kubernetes holds all it needs (#1731).
            manager = TaskPods(cluster)
            manager.controller = Mock(return_value=controller)
            body = dict(placement=value, lease_expires_at=int(time.time()) + lease)
            if path == '/v2/pods/ensure':
                body['capacity_bytes'] = value['capacity']['storage_bytes']
            manager.request(value['task_id'], path, body, ensure)
            manager.controller.assert_called_once_with(original)

        def claim_bytes():
            claim = cluster.claims['task-layer-' + original['layer_id']]
            return int(claim['spec']['resources']['requests']['storage'])

        send(original)
        self.assertEqual(claim_bytes(), 1 << 30)
        with self.assertRaises(ExecutionPodError):
            send(grown, lease=-5)
        # A larger reservation on any call asks Kubernetes to grow the claim; the Pod keeps its placement.
        send(grown, '/v2/commands/submit')
        self.assertEqual(claim_bytes(), 2 << 30)
        send(grown)
        request = sent[-1][1]
        self.assertEqual(request['capacity_bytes'], 2 << 30)
        self.assertEqual(request['placement'], original)
        # The claim is the record now: a smaller reservation is refused.
        with self.assertRaises(ExecutionPodError) as smaller:
            send(original, '/v2/commands/submit')
        self.assertEqual(smaller.exception.detail['reason'], 'placement_storage_changed')
        for changed in (dict(grown, capacity=dict(grown['capacity'], cpu_millis=2000)),
                        dict(grown, task_id=str(uuid4())), dict(grown, layer_id=str(uuid4()))):
            with self.assertRaises(ExecutionPodError):
                send(changed)
        controller.stop.assert_not_called()
        self.assertEqual([path for path, _ in sent], ['/v2/pods/ensure', '/v2/commands/submit', '/v2/pods/ensure'])
        self.assertEqual(cluster.files(), [])

    def test_placement_accepts_legacy_bindings_and_validates_capacity(self):
        task = binding()
        capacity = {'cpu_millis': 1000, 'memory_bytes': 2 << 30, 'storage_bytes': 10 << 30}
        self.assertEqual(placement(task, task['task_id']), task)
        self.assertEqual(placement(dict(task, capacity=capacity), task['task_id'])['capacity'], capacity)
        for bad in (
            None, {'cpu_millis': 1000}, dict(capacity, extra=1), dict(capacity, cpu_millis=0),
            dict(capacity, memory_bytes='2G'), dict(capacity, storage_bytes=True),
        ):
            with self.subTest(capacity=bad), self.assertRaisesRegex(ValueError, 'capacity'):
                placement(dict(task, capacity=bad), task['task_id'])

    def test_placement_rejects_unknown_fields_and_invalid_patches(self):
        task = binding()
        for field in ('unknown', 'patch', 'inherited'):
            with self.subTest(field=field), self.assertRaises(ValueError):
                placement({**task, field: {}}, task['task_id'])

    def send(self, manager, route, task, **body):
        return manager.request(
            task['task_id'],
            route,
            {'placement': task, 'lease_expires_at': int(time.time()) + 30, **body},
            lambda _controller, _path, _body: {'quiescent': True},
        )

    def test_handover_follows_server_generations_without_owner_assertions(self):
        from execution_pod import ExecutionPodError

        cluster = FakeKube(self.root)
        stopped, sent = [], []
        manager = TaskPods(cluster)
        manager.controller = cluster.stopping_controller(stopped)
        original = binding()
        successor = dict(original, task_id=str(uuid4()), pod_generation=3, task_generation=3)
        lease = int(time.time()) + 30
        owner = dict(fence={k: successor[k] for k in ('pod_id', 'pod_generation', 'task_id', 'task_generation')},
                     layer_id=original['layer_id'], scratch_space_id=original['scratch_space_id'], expires_at=lease)

        def send(row, on=manager, **body):
            return on.request(row['task_id'], '/v2/pods/ensure', dict(body, placement=row, lease_expires_at=lease),
                              cluster.ensure_dispatch(sent))

        send(original)
        # A newer server generation of the row takes the Layer over: the old Pod stops first, and
        # the owner assertion the old protocol needed never reaches the controller (ADR 0217).
        send(successor, confirmed_layer_owner=owner)
        self.assertEqual(stopped, [(allocation_key(original), 'stopped')])
        self.assertNotIn('confirmed_layer_owner', sent[-1][1])
        claim = cluster.claims['task-layer-' + original['layer_id']]
        labels = claim['metadata']['labels']
        self.assertEqual((labels['aidash.run/pod-generation'], labels['aidash.run/task-generation']), ('3', '3'))
        # The older Task generation never takes the Layer back, in this Runner life or the next.
        with self.assertRaises(ExecutionPodError) as again:
            send(original)
        self.assertEqual(again.exception.detail['reason'], 'stopped_pod_needs_new_generation')
        with self.assertRaises(ExecutionPodError) as late:
            send(original, on=TaskPods(cluster))
        self.assertEqual(late.exception.detail['reason'], 'placement_not_successor')
        cluster.pods.clear()
        with self.assertRaises(ExecutionPodError) as older:
            send(dict(original, pod_generation=4), on=TaskPods(cluster))
        self.assertEqual(older.exception.detail['reason'], 'claim_newer_task')
        # A claim of another Scratch Space under the Layer's name is never mounted.
        labels['aidash.run/scratch-space'] = str(uuid4())
        with self.assertRaises(ExecutionPodError) as foreign:
            send(dict(successor, pod_generation=5, task_generation=5), on=TaskPods(cluster))
        self.assertEqual(foreign.exception.code, 'unconfirmed_layer_volume')
        self.assertEqual(len(sent), 2)

    def test_offline_prune_rejects_a_stopped_successors_claim_before_dispatch(self):
        from execution_pod import ExecutionPodError
        from unittest.mock import Mock

        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        row = binding()
        claim = cluster.claim(row)
        manager.watch.sync('volumes')
        # The same PVC outlives both Pods. The watch still shows the old holder.
        claim['metadata']['labels']['aidash.run/task-generation'] = '2'
        cluster.put('claims', claim)
        dispatch = Mock()
        with self.assertRaises(ExecutionPodError) as stale:
            manager.request(row['task_id'], '/v2/layer/prune', dict(placement=row, digest=sha(b'{}')), dispatch)
        self.assertEqual(stale.exception.detail['reason'], 'claim_newer_task')
        dispatch.assert_not_called()

    def test_quiesce_of_a_newer_placement_waits_until_the_server_stops_the_old_pod(self):
        from execution_pod import ExecutionPodError

        task = binding()
        cluster = FakeKube(self.root)
        stopped = []
        manager = TaskPods(cluster)
        manager.controller = cluster.stopping_controller(stopped)
        manager.request(task['task_id'], '/v2/pods/ensure',
                        {'placement': task, 'lease_expires_at': int(time.time()) + 30}, cluster.ensure_dispatch())
        newer = dict(task, pod_generation=2, task_generation=2)
        # The Runner never stops a Pod to serve a newer placement; the server's StopPod comes first.
        with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
            self.send(manager, '/v2/layer/quiesce', newer)
        self.assertEqual(stopped, [])
        self.assertIn(cluster.pod_name(task), cluster.pods)
        self.assertEqual(self.send(manager, '/v2/pods/stop', task), {'stopped': True})
        self.assertEqual(self.send(manager, '/v2/layer/quiesce', newer), {'quiescent': True})
        self.assertEqual(stopped, [(allocation_key(task), 'stopped')])

    def test_quiesce_still_refuses_other_layers_and_older_or_equal_generations(self):
        from execution_pod import ExecutionPodError

        task = binding()
        cluster = FakeKube(self.root)
        stopped = []
        manager = TaskPods(cluster)
        manager.controller = cluster.stopping_controller(stopped)
        newer = dict(task, pod_generation=2, task_generation=2)
        manager.request(newer['task_id'], '/v2/pods/ensure',
                        {'placement': newer, 'lease_expires_at': int(time.time()) + 30}, cluster.ensure_dispatch())
        for bad, check in [
            (dict(newer, layer_id=str(uuid4()), pod_generation=3, task_generation=3), 'another Layer'),
            (task, 'not a newer generation'),
            (dict(newer, task_generation=1, pod_generation=3), 'not a newer generation'),
            (dict(newer, pod_generation=2, task_generation=2, scratch_space_id=str(uuid4())), None),
        ]:
            logged = io.StringIO()
            with redirect_stderr(logged), self.assertRaisesRegex(
                ExecutionPodError, 'placement has changed'
            ):
                self.send(manager, '/v2/layer/quiesce', bad)
            if check:
                self.assertIn('route=/v2/layer/quiesce', logged.getvalue())
                self.assertIn(f"pod_id={task['pod_id']}", logged.getvalue())
                self.assertIn('marker(pod_generation, task_generation)=(2, 2)', logged.getvalue())
        self.assertEqual(stopped, [])

    def test_empty_pool_claim_keeps_pod_and_pvc(self):
        from task_pods import pod_identity
        from pod_base import claim_task

        task = binding()
        task['layer_id'] = task['pod_id']
        empty = dict(task, task_id=None, task_generation=None)
        assert allocation_key(task) == allocation_key(empty)
        assert pod_identity(task) == pod_identity(empty)
        cluster = FakeKube(self.root)
        warm = cluster.pod(empty)
        claim = cluster.claim(empty)
        manager = TaskPods(cluster)
        manager.controller = lambda _: SimpleNamespace(backend=SimpleNamespace(root=self.root / 'controller'))
        sent = []
        manager.request(
            task['task_id'],
            '/v2/pods/ensure',
            {'placement': task, 'lease_expires_at': int(time.time()) + 30},
            cluster.ensure_dispatch(sent),
        )
        # The Warm Pod and its claim stay; their labels and the Pod's placement now name the Task.
        self.assertIs(cluster.pods[cluster.pod_name(task)], warm)
        self.assertIs(cluster.claims['task-layer-' + task['layer_id']], claim)
        self.assertEqual(json.loads(warm['metadata']['annotations']['aidash.run/task-placement']), task)
        self.assertEqual(warm['metadata']['labels']['aidash.run/task-generation'], '1')
        self.assertEqual(claim['metadata']['labels']['aidash.run/task-generation'], '1')
        self.assertEqual(sent[0][1]['placement'], task)
        self.assertFalse(any(call[0] == 'delete' for call in cluster.calls))
        self.assertEqual(cluster.files(), [])
        self.replace('pod_base.TASK_BINDING', str(self.root / 'kernel-claim'))
        env = patch.dict('os.environ', AIDASH_POD_PLACEMENT=json.dumps(pod_identity(empty)))
        env.start()
        self.addCleanup(env.stop)
        claim_task(task)
        claim_task(task)
        with self.assertRaises(ValueError):
            claim_task(dict(task, task_id=str(uuid4())))
        with self.assertRaises(ValueError):
            claim_task(dict(task, pod_generation=2))

    def test_replaced_uid_cannot_renew_the_same_server_generation(self):
        manager = TaskPods(FakeKube(self.root))
        row = binding()
        uid = str(uuid4())
        self.assertTrue(manager.observe_uid(row, uid))
        self.assertFalse(manager.observe_uid(row, str(uuid4())))
        self.assertTrue(manager.observe_uid(row, uid))
        # Each generation binds its own incarnation; an ended one binds none. Nothing is written.
        self.assertTrue(manager.observe_uid(dict(row, pod_generation=2), str(uuid4())))
        manager.watch.ended.add((row['pod_id'], row['pod_generation']))
        self.assertFalse(manager.observe_uid(row, uid))
        self.assertEqual(manager.runner.files(), [])

    def test_confirmed_pool_retirement_does_not_delete_twice(self):
        from execution_pod import ExecutionPodError
        from unittest.mock import MagicMock

        cluster = FakeKube(self.root)
        spare = dict(binding(), task_id=None, task_generation=None)
        spare['layer_id'] = spare['pod_id']
        cluster.pod(spare)
        cluster.claim(spare)
        row = dict(pod_id=spare['pod_id'], scratch_space_id=spare['scratch_space_id'],
                   action='retire', generation=2)
        outcomes = iter([RuntimeError('unconfirmed'), None])

        def stop(_key, reason=None):
            outcome = next(outcomes)
            if outcome is not None:
                raise outcome
            cluster.pods.pop(cluster.pod_name(spare))

        controller = MagicMock()
        controller.stop.side_effect = stop
        manager = TaskPods(cluster)
        manager.controller = lambda _: controller
        # A Warm Pod of another Scratch Space is another allocation.
        with self.assertRaises(ExecutionPodError) as changed:
            manager.pool(dict(row, scratch_space_id=str(uuid4())))
        self.assertEqual(changed.exception.detail['reason'], 'pool_allocation_changed')
        with self.assertRaisesRegex(RuntimeError, 'unconfirmed'):
            manager.pool(row)
        self.assertEqual(manager.pool(row), {'retired': True})
        self.assertEqual((cluster.pods, cluster.claims), ({}, {}))
        self.assertEqual(manager.pool(row), {'retired': True})
        with self.assertRaises(ExecutionPodError) as warm:
            manager.pool(dict(row, action='warm'))
        self.assertEqual(warm.exception.detail['reason'], 'pool_allocation_retired')
        # After a restart Kubernetes is the record: nothing is left to stop or delete.
        retry = TaskPods(cluster)
        retry.controller = lambda _: controller
        deletes = sum(call[0] == 'delete' for call in cluster.calls)
        self.assertEqual(retry.pool(row), {'retired': True})
        self.assertEqual(controller.stop.call_count, 2)
        self.assertEqual(sum(call[0] == 'delete' for call in cluster.calls), deletes)
        self.assertEqual(cluster.files(), [])

    def test_pool_retirement_fences_a_delayed_first_warm(self):
        from execution_pod import ExecutionPodError
        from unittest.mock import MagicMock

        manager = TaskPods(FakeKube(self.root))
        manager.controller = lambda _: MagicMock()
        row = dict(pod_id=str(uuid4()), scratch_space_id=str(uuid4()), generation=2)
        assert manager.pool(dict(row, action='retire')) == {'retired': True}
        with self.assertRaisesRegex(ExecutionPodError, 'retired'):
            manager.pool(dict(row, action='warm'))

    def test_probe_refuses_expired_placement_without_accepting_missing_evidence(self):
        import sys

        from execution_pod import ExecutionPodController, ExecutionPodError, v2_network_policy
        from task_pods import TaskBackend

        row = binding()
        key = (row['pod_id'], row['pod_generation'])
        config = dict(
            namespace='test', proxy_namespace='test', proxy_selector={'app': 'proxy'},
            proxy_endpoint='https://10.0.0.1:443', helper_image='helper',
        )
        policy = v2_network_policy(config)
        pod = dict(
            metadata=dict(name='target', labels=policy['spec']['podSelector']['matchLabels']),
            spec=dict(nodeName='node'),
            status=dict(podIP='10.0.0.2', hostIP='10.0.0.3'),
        )
        deleted = []
        marker = self.root / 'listener-started'

        def kube(args, *_args, **_kwargs):
            if args[:2] == ['get', 'networkpolicies']:
                reply = {'items': [policy]}
            elif args[:2] == ['get', 'pod']:
                reply = {'status': {'podIP': '10.0.0.4'}}
            elif args[0] == 'exec':
                reply = dict(peer=True, node=True, metadata=True, internet=True, gateway=True)
            elif args[0] == 'delete':
                deleted.append(args[1])
                return
            else:
                return
            return SimpleNamespace(stdout=json.dumps(reply).encode())

        # A refused listener exits without a JSON port. The admission wrapper
        # must distinguish a stale placement from missing evidence on a live one.
        runner = SimpleNamespace(
            command=[sys.executable, '-I', '-c', 'import sys; open(sys.argv[1], "w").close()', str(marker)],
            environment={}, task_pods=SimpleNamespace(deadlines={}),
            prepare_helper_exec=lambda args: (args, b''), kube=kube,
            guard_execution_pod=lambda *a, **kw: dict(port=8080, reachable=True),
        )
        controller = ExecutionPodController(TaskBackend(runner, row, self.root), config)
        for deadline, expected in ((100, 'stale_generation'), (125, 'admission_failed')):
            with self.subTest(deadline=deadline), patch('task_pods.time.time', return_value=100):
                runner.task_pods.deadlines[key] = deadline
                deleted.clear()
                with self.assertRaises(ExecutionPodError) as raised:
                    controller._verify_network_pod(pod, {'docker_enabled': False}, 'container', 1)
                self.assertEqual(raised.exception.code, expected, str(raised.exception))
                self.assertEqual(marker.exists(), deadline > 100)
                self.assertEqual(deleted, ['pod', 'networkpolicy'])
                if deadline == 100:
                    self.assertEqual(raised.exception.detail['reason'], 'lease_expired')

    def test_lease_confirmation_rejects_expired_and_unbounded_deadlines(self):
        from execution_pod import ExecutionPodError

        manager = TaskPods(SimpleNamespace(root=self.root))
        key = (str(uuid4()), 1)
        with patch('task_pods.time.time', return_value=100):
            manager.confirm(key, 125)
            manager.confirm(key, 110)
            self.assertEqual(manager.deadlines[key], 125)
            for deadline in (100, 132, None):
                with self.assertRaises(ExecutionPodError):
                    manager.confirm(key, deadline)

    def test_a_file_call_after_an_idle_stop_is_refused_until_the_new_generation_is_ensured(self):
        # #1376: the server places a new generation after the idle stop. A file call that names
        # it never acts beside another generation's Pod, and one naming the stopped generation is
        # refused before dispatch, so the caller ensures the new Pod and sends it again.
        from execution_pod import ExecutionPodError

        cluster = FakeKube(self.root)
        stopped, sent = [], []
        manager = TaskPods(cluster)
        manager.controller = cluster.stopping_controller(stopped)
        ensure = cluster.ensure_dispatch(sent)

        def call(path, row):
            return manager.request(row['task_id'], path,
                                   {'placement': row, 'lease_expires_at': int(time.time()) + 30}, ensure)

        first = binding()
        call('/v2/pods/ensure', first)
        second = dict(first, pod_generation=2, task_generation=2)
        with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
            call('/v2/files/patch', second)
        self.assertEqual([path for path, _ in sent], ['/v2/pods/ensure'])
        # The idle stop removes the first Pod and the watch reports its end.
        manager.watch.apply('pods', 'DELETED', cluster.pods.pop(cluster.pod_name(first)))
        with self.assertRaisesRegex(ExecutionPodError, 'waiting for a new server generation'):
            call('/v2/files/patch', first)
        call('/v2/pods/ensure', second)
        call('/v2/files/patch', second)
        self.assertEqual(stopped, [])
        self.assertEqual(sent[-1][0], '/v2/files/patch')
        self.assertEqual(sent[-1][1]['scratch_space_id'], allocation_key(second))

    def test_thread_wipe_receipt_survives_idle_generation_and_is_scoped_to_one_request(self):
        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        row = binding()
        cluster.claim(row)
        request = dict(
            placement=row,
            thread_id=str(uuid4()),
            wipe_ticket='123',
            lease_expires_at=int(time.time()) + 25,
            settings={'scratch_space_id': row['scratch_space_id']},
        )

        def send(route, dispatch):
            return manager.request(row['task_id'], '/v2/files/' + route, request, dispatch)

        self.assertEqual(send('clear-status', None), {'wiped': False, 'volume': 'present'})
        with patch.object(manager, 'controller', return_value=object()):
            self.assertEqual(send('clear-thread', lambda *_: {'cleared': True}), {'cleared': True})
        # The receipt is a claim annotation: it outlives the Pod generation and the Runner object.
        request['placement'] = dict(row, pod_generation=2, task_generation=2)
        manager = TaskPods(cluster)
        self.assertEqual(send('clear-status', None), {'wiped': True, 'volume': 'present'})
        request['wipe_ticket'] = '124'
        self.assertEqual(send('clear-status', None), {'wiped': False, 'volume': 'present'})
        self.assertEqual(cluster.files(), [])

    def test_delayed_wipe_cannot_clear_again_or_overwrite_a_later_receipt(self):
        from execution_pod import ExecutionPodError
        from task_pods import THREAD_WIPE

        cluster = FakeKube(self.root)
        row = binding()
        claim = cluster.claim(row)
        thread = str(uuid4())
        manager = TaskPods(cluster)
        request = dict(placement=row, thread_id=thread, wipe_ticket='4294967290',
                       settings={'scratch_space_id': row['scratch_space_id']})
        calls = []

        def dispatch(_, path, body):
            self.assertEqual(path, '/v2/files/clear-thread')
            self.assertNotIn('precondition', body)
            calls.append(body['wipe_ticket'])
            return {'cleared': True}

        def status():
            return manager.request(row['task_id'], '/v2/files/clear-status',
                                   dict(request, include_precondition=True), None)

        def clear(body):
            with patch.object(manager, 'controller', return_value=object()):
                return manager.request(row['task_id'], '/v2/files/clear-thread', body, dispatch)

        before = status()
        self.assertEqual(before['precondition'], {'claim_uid': claim['metadata']['uid'], 'receipt': None})
        first = dict(request, wipe_ticket={'ticket': request['wipe_ticket'], **before['precondition']})
        # A guarded request cannot be silently downgraded by an older Runner
        # that accepts only decimal ticket strings.
        with self.assertRaises(ValueError):
            clear(dict(request, wipe_ticket={'ticket': '9', 'claim_uid': claim['metadata']['uid']}))
        self.assertEqual(clear(first), {'cleared': True})
        # Lose the response, restart the Runner, then deliver a duplicate.
        manager = TaskPods(cluster)
        self.assertEqual(clear(first), {'cleared': True})
        self.assertEqual(calls, ['4294967290'])

        # Ticket equality is meaningful even across transaction ID wrap.
        request['wipe_ticket'] = '7'
        second = dict(request, wipe_ticket={'ticket': '7', **status()['precondition']})
        self.assertEqual(second['wipe_ticket']['receipt'], '4294967290')
        self.assertEqual(clear(second), {'cleared': True})
        with self.assertRaisesRegex(ExecutionPodError, 'Thread wipe'):
            clear(first)
        self.assertTrue(status()['wiped'])
        self.assertEqual(claim['metadata']['annotations'][THREAD_WIPE + thread], '7')
        # Even the expected previous receipt (absent) cannot identify a volume.
        replacement = cluster.claim(row)
        with self.assertRaisesRegex(ExecutionPodError, 'Thread wipe'):
            clear(first)
        self.assertNotIn(THREAD_WIPE + thread, replacement['metadata'].get('annotations', {}))
        self.assertEqual(calls, ['4294967290', '7'])

    def test_wipe_receipt_is_conditional_on_the_claim_that_was_cleared(self):
        from execution_pod import ExecutionPodError
        from task_pods import THREAD_WIPE

        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        row = binding()
        claim = cluster.claim(row)
        thread = str(uuid4())
        request = dict(placement=row, thread_id=thread,
                       settings={'scratch_space_id': row['scratch_space_id']},
                       wipe_ticket={'ticket': '17', 'claim_uid': claim['metadata']['uid'], 'receipt': None})

        def competing_write(*_):
            claim['metadata']['annotations'] = {THREAD_WIPE + thread: '21'}
            cluster.put('claims', claim)
            return {'cleared': True}

        with patch.object(manager, 'controller', return_value=object()):
            with self.assertRaisesRegex(ExecutionPodError, 'Thread wipe'):
                manager.request(row['task_id'], '/v2/files/clear-thread', request, competing_write)
        self.assertEqual(claim['metadata']['annotations'][THREAD_WIPE + thread], '21')

    def wipe_status(self, cluster, row, ticket='123', thread=None):
        request = dict(placement=row, thread_id=thread or str(uuid4()), wipe_ticket=ticket,
                       lease_expires_at=int(time.time()) + 25)
        return TaskPods(cluster).request(row['task_id'], '/v2/files/clear-status', request, None)

    def test_thread_wipe_status_is_wiped_only_for_this_tickets_receipt(self):
        from task_pods import THREAD_WIPE

        cluster = FakeKube(self.root)
        row = binding()
        thread = str(uuid4())
        claim = cluster.claim(row)
        claim['metadata']['annotations'] = {THREAD_WIPE + thread: '123'}
        self.assertEqual(self.wipe_status(cluster, row, '123', thread), {'wiped': True, 'volume': 'present'})

    def test_thread_wipe_status_is_not_wiped_without_or_with_another_receipt(self):
        from task_pods import THREAD_WIPE

        cluster = FakeKube(self.root)
        row = binding()
        thread = str(uuid4())
        claim = cluster.claim(row)
        self.assertEqual(self.wipe_status(cluster, row, '123', thread), {'wiped': False, 'volume': 'present'})
        claim['metadata']['annotations'] = {THREAD_WIPE + thread: '122', THREAD_WIPE + str(uuid4()): '123'}
        self.assertEqual(self.wipe_status(cluster, row, '123', thread), {'wiped': False, 'volume': 'present'})

    def test_thread_wipe_status_of_an_absent_claim_is_never_wiped(self):
        # A Stowed Layer has no claim, but its stored copy still holds the
        # Thread's files: an absent claim is reported, never read as a wipe.
        cluster = FakeKube(self.root)
        row = binding()
        self.assertEqual(self.wipe_status(cluster, row), {'wiped': False, 'volume': 'absent'})

    def test_thread_wipe_status_raises_on_an_api_error_instead_of_reading_absent(self):
        cluster = FakeKube(self.root)
        row = binding()
        cluster.claim(row)
        real = cluster.kube
        failure = SimpleNamespace(returncode=1, stdout=b'',
                                  stderr=b'Error from server (InternalError): etcdserver: request timed out')

        def failing(arguments, *args, check=True, **kwargs):
            if arguments[:2] == ['get', 'pvc']:
                if check:
                    raise RuntimeError(failure.stderr.decode())
                return failure
            return real(arguments, *args, check=check, **kwargs)

        with patch.object(cluster, 'kube', failing):
            with self.assertRaisesRegex(RuntimeError, 'InternalError'):
                self.wipe_status(cluster, row)

        # A runner whose wrapper does not raise still never turns the failure into "absent".
        def ignoring(arguments, *args, check=True, **kwargs):
            return failure if arguments[:2] == ['get', 'pvc'] else real(arguments, *args, check=check, **kwargs)

        with patch.object(cluster, 'kube', ignoring):
            with self.assertRaisesRegex(RuntimeError, 'reading pvc/task-layer-'):
                self.wipe_status(cluster, row)

    def test_checkpoint_before_the_first_ensure_streams_only_a_layer_that_exists(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import ArchiveStream, empty_archive
        from unittest.mock import Mock

        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        row = binding()
        request = dict(placement=row, checkpoint={'of': 'stint', 'id': str(uuid4())},
                       lease_expires_at=int(time.time()) + 25)
        dispatch = Mock()

        def capture(**extra):
            return manager.request(row['task_id'], '/v2/layer/checkpoint', dict(request, **extra), dispatch)

        # Before the first ensure there is no claim: the Layer is gone and nothing is created.
        with self.assertRaises(ExecutionPodError) as gone:
            capture()
        self.assertEqual(gone.exception.code, 'layer_gone')
        # A claim that never bound has no upper: an empty archive, without a reader Pod.
        cluster.claim(row, bound=False)
        reply = capture()
        self.assertIsInstance(reply, ArchiveStream)
        self.assertEqual(b''.join(reply.chunks), empty_archive())
        # Inspection and Runner archives are gone: the server keeps the copy in the blob store.
        with self.assertRaises(ValueError):
            capture(inspect_only=True)
        with self.assertRaises(ValueError):
            capture(checkpoint={'of': 'final', 'id': 0})
        dispatch.assert_not_called()
        self.assertFalse(any(call[0] == 'create' for call in cluster.calls))
        self.assertEqual(cluster.files(), [])

    def test_checkpoint_close_before_first_chunk_releases_reader(self):
        from handler_fixture import Handler
        from unittest.mock import Mock

        cluster = FakeKube(self.root, config=dict(runtime_class='gvisor', helper_image='trusted'))
        manager = TaskPods(cluster)
        row = binding()
        cluster.claim(row)
        with patch('layer_checkpoint.subprocess.Popen') as start, patch('threading.Timer') as timer:
            process = start.return_value
            process.stdout = io.BytesIO(b'archive')
            stream = manager.request(row['task_id'], '/v2/layer/checkpoint',
                                     dict(placement=row, checkpoint={'of': 'final', 'id': 1}), Mock())
            self.assertEqual(len(cluster.pods), 1)
            handler = Mock()
            handler.end_headers.side_effect = BrokenPipeError()
            Handler.send_stream(handler, '/v2/layer/checkpoint', stream, time.monotonic())
            stream.close()
            self.assertFalse(cluster.pods, "checkpoint reader still mounted")
            timer.return_value.cancel.assert_called_once()
            process.kill.assert_called_once()
            process.wait.assert_called_once()
            self.assertTrue(process.stdout.closed)

    def test_bound_checkpoint_streams_over_http_and_aborts_incomplete_stream(self):
        import http.client
        import sys
        import threading
        from http.server import ThreadingHTTPServer
        from uuid import UUID, uuid5
        from handler_fixture import Handler

        cluster = FakeKube(self.root)
        cluster.command = [sys.executable, '-I', '-c']
        manager = TaskPods(cluster)
        row = binding()
        cluster.claim(row)

        class TestHandler(Handler):
            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(('127.0.0.1', 0), TestHandler)
        server.runner = SimpleNamespace(task_pods=manager, token='t' * 32)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

        seen_idents = []
        mode = {'script': "import sys; sys.stdout.buffer.write(b'tar-1'); sys.stdout.buffer.flush(); sys.stdout.buffer.write(b'tar-2')"}

        from contextlib import contextmanager

        @contextmanager
        def fake_archive_command(_controller, _name, ident, action='read-layer'):
            seen_idents.append((ident, action))
            yield [mode['script']], b''

        def post(ckpt):
            conn = http.client.HTTPConnection('127.0.0.1', server.server_port, timeout=5)
            try:
                conn.request(
                    'POST', f"/v3/tasks/{row['task_id']}/layer/checkpoint",
                    json.dumps({'placement': row, 'checkpoint': ckpt, 'lease_expires_at': int(time.time()) + 25}),
                    {'Authorization': 'Bearer ' + 't' * 32},
                )
                resp = conn.getresponse()
                return resp.status, dict(resp.getheaders()), resp.read()
            finally:
                conn.close()

        with patch('layer_checkpoint.archive_command', fake_archive_command):
            status, headers, body = post({'of': 'final', 'id': 2})
            self.assertEqual(status, 200)
            self.assertEqual(headers['Content-Type'], 'application/x-tar')
            self.assertEqual(headers['Transfer-Encoding'], 'chunked')
            self.assertEqual(body, b'tar-1tar-2')
            self.assertEqual(seen_idents, [(str(uuid5(UUID(row['layer_id']), 'final:2')), 'read-layer')])
            self.assertEqual(cluster.files(), [])

            # Failure before the first byte answers 503 JSON, never an empty 200 archive.
            mode['script'] = "import sys; sys.stderr.write('boom'); sys.exit(1)"
            status, _, err_body = post({'of': 'stint', 'id': str(uuid4())})
            self.assertEqual(status, 503)
            self.assertEqual(json.loads(err_body)['code'], 'runner_unavailable')

            # Failure after the first byte aborts the chunked stream without the final 0-chunk.
            mode['script'] = "import sys; sys.stdout.buffer.write(b'partial'); sys.stdout.buffer.flush(); sys.exit(1)"
            with self.assertRaises(http.client.IncompleteRead) as cut:
                post({'of': 'stint', 'id': str(uuid4())})
            self.assertEqual(cut.exception.partial, b'partial')

            # Another live generation's Pod on the same Layer refuses before streaming.
            cluster.pod(dict(row, pod_generation=2, task_generation=2))
            status, _, conflict = post({'of': 'stint', 'id': str(uuid4())})
            self.assertEqual(status, 409)
            self.assertEqual(json.loads(conflict)['code'], 'stale_generation')

    def test_never_bound_layer_can_be_consumed_after_capacity_returns(self):
        from execution_pod import ExecutionPodController, ExecutionPodError
        from layer_checkpoint import ArchiveStream, checkpoint, empty_archive
        from unittest.mock import Mock

        manager = TaskPods(FakeKube(self.root))
        b = binding()
        key = allocation_key(b)
        journal = manager.root / b['pod_id'] / key
        journal.mkdir(parents=True)
        claim_name = 'task-layer-' + b['layer_id']
        claim = {
            'metadata': {'name': claim_name, 'uid': str(uuid4()), 'labels': {
                'aidash.run/task-layer': b['layer_id'],
                'aidash.run/scratch-space': b['scratch_space_id']}},
            'status': {'phase': 'Pending'},
            'spec': {'resources': {'requests': {'storage': str(5 << 30)}}},
        }
        backend = Mock(root=journal, binding=b)
        config = dict(namespace='sandbox', runtime_class='gvisor', resolved_image_source='imageVolume',
                      helper_image='helper@sha256:' + 'b' * 64, claim_name=claim_name)
        controller = ExecutionPodController(backend, config, admitted=True)
        controller._get = lambda kind, _: claim if kind == 'pvc' else None
        manager.controller = lambda _: controller
        request = dict(placement=b, checkpoint={'of': 'stint', 'id': str(uuid4())},
                       lease_expires_at=int(time.time()) + 25)

        def capture(**extra):
            return manager.request(b['task_id'], '/v2/layer/checkpoint', dict(request, **extra), checkpoint)

        with patch.object(controller, '_get', return_value=None):
            with self.assertRaises(ExecutionPodError) as missing:
                capture()
            self.assertEqual(missing.exception.code, 'layer_gone')

        claim['status']['phase'] = 'Lost'
        with self.assertRaisesRegex(ValueError, 'volume unavailable'):
            capture()
        claim['status']['phase'] = 'Pending'
        # The claim alone says it never bound; no Runner record is consulted (#1731).
        reply = capture()
        self.assertIsInstance(reply, ArchiveStream)
        self.assertEqual(b''.join(reply.chunks), empty_archive())
        backend.kube.assert_not_called()

        # The next consumer can bind the same claim without discarding a volume.
        backend.kube_json.return_value = {'items': []}
        pod = {'metadata': {'uid': 'ready'}, 'spec': {}}
        def admit(*_):
            claim['spec']['volumeName'] = 'available'
            claim['status']['phase'] = 'Bound'
            controller._get = lambda kind, _: pod if kind == 'pod' else claim
        controller._admit_pod = admit
        controller._verify_running_pod = lambda *_: 'ready'
        controller._pod_receipt = lambda *_: {'ready': True}
        settings = dict(scratch_space_id=key, placement=b, image='guest@sha256:' + 'a' * 64,
                        cpu=1, memory_bytes=2 << 30, capacity_bytes=5 << 30, docker_enabled=False)
        with patch('task_pods.prepare_node_cache'):
            self.assertTrue(controller.ensure(settings)['ready'])
        created = [json.loads(call.args[1]) for call in backend.kube.call_args_list
                   if call.args[0][0] == 'create']
        self.assertEqual([item['kind'] for item in created], ['Pod'])
        scratch = next(v for v in created[0]['spec']['volumes'] if v['name'] == 'scratch')
        self.assertEqual(scratch['persistentVolumeClaim']['claimName'], claim_name)

    def test_stopped_layer_checkpoint_uses_a_fenced_read_only_reader(self):
        from layer_checkpoint import READER_START_SECONDS, archive_command

        row = binding()
        calls = []
        backend = SimpleNamespace(
            binding=row,
            kube=lambda args, data=None, **_: calls.append((args, data)),
        )
        stint = str(uuid4())
        reader_name = 'layer-read-' + stint
        old = {
            'metadata': {
                'labels': {'aidash.run/checkpoint': stint},
                'annotations': {'aidash.run/task-placement': json.dumps(row, sort_keys=True)},
            },
            'spec': {'volumes': [{'name': 'layer', 'persistentVolumeClaim': {'readOnly': True}}]},
        }
        claim = {
            'metadata': {'uid': 'claim-uid', 'labels': {'aidash.run/task-layer': row['layer_id'],
                                                         'aidash.run/scratch-space': row['scratch_space_id']}},
            'spec': {'volumeName': 'local-volume'},
            'status': {'phase': 'Bound'},
        }
        controller = SimpleNamespace(
            backend=backend,
            config={
                'claim_name': 'task-layer-' + row['layer_id'],
                'helper_image': 'trusted',
                'runtime_class': 'runsc',
            },
            _get=lambda kind, name: (
                claim if kind == 'pvc'
                else {'spec': {'claimRef': {'uid': 'claim-uid'}}} if kind == 'pv'
                else old if name == reader_name else None
            ),
        )
        started = int(time.time())
        with archive_command(controller, 'absent', stint) as (command, _):
            self.assertEqual(calls[0][0][:3], ['delete', 'pod', reader_name])
            spec = json.loads(calls[1][1])['spec']
            self.assertFalse(spec['volumes'][0]['persistentVolumeClaim'].get('readOnly', False))
            self.assertEqual(
                spec['volumes'][0]['persistentVolumeClaim']['claimName'],
                controller.config['claim_name'],
            )
            reader = spec['containers'][0]
            self.assertEqual(reader['image'], 'trusted')
            self.assertTrue(reader['volumeMounts'][0]['readOnly'])
            self.assertEqual(json.loads(command[-2]), row)
            # The reader refuses a start after the window the Runner gave it, not a lease file.
            self.assertTrue(started + READER_START_SECONDS <= int(command[-1]) <= int(time.time()) + READER_START_SECONDS)
        self.assertEqual(calls[-1][0][:3], ['delete', 'pod', 'layer-read-' + stint])
        # A claim of another Layer is never read.
        claim['metadata']['labels']['aidash.run/task-layer'] = str(uuid4())
        from execution_pod import ExecutionPodError
        with self.assertRaises(ExecutionPodError) as foreign:
            with archive_command(controller, 'absent', stint):
                pass
        self.assertEqual(foreign.exception.code, 'unconfirmed_layer_volume')

    def test_missing_layer_volume_is_reported_and_never_leaves_a_pending_reader(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import archive_command

        row = binding()
        stint = str(uuid4())
        reader_name = 'layer-read-' + stint
        calls = []
        stale = {
            'metadata': {
                'labels': {'aidash.run/checkpoint': stint},
                'annotations': {'aidash.run/task-placement': json.dumps(row, sort_keys=True)},
            },
            'spec': {'volumes': [{'name': 'layer', 'persistentVolumeClaim': {'claimName': 'gone'}}]},
        }
        backend = SimpleNamespace(
            binding=row,
            runner=SimpleNamespace(task_pods=SimpleNamespace(deadlines={})),
            kube_json=lambda _: {'items': []},
            kube=lambda args, data=None, **_: calls.append((args, data)),
        )
        controller = SimpleNamespace(
            backend=backend,
            config={
                'claim_name': 'task-layer-' + row['layer_id'],
                'helper_image': 'trusted',
                'runtime_class': 'runsc',
            },
            _get=lambda kind, name: None if kind == 'pvc' else stale if name == reader_name else None,
        )
        with self.assertRaises(ExecutionPodError) as raised:
            with archive_command(controller, 'absent', stint, 'prune-layer'):
                pass
        self.assertEqual(raised.exception.code, 'layer_gone')
        self.assertEqual(calls[0][0][:3], ['delete', 'pod', reader_name])
        self.assertFalse(any(call[0][0] == 'create' for call in calls))

    def test_uninitialized_checkpoint_is_empty_but_missing_existing_upper_is_an_error(self):
        import tarfile
        from layer_checkpoint import archive

        (self.root / 'lost+found').mkdir()
        (self.root / '.space-reserve').touch()
        upper = self.root / 'upper'
        data = io.BytesIO()
        archive(upper, data, allow_uninitialized=True)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.getmembers(), [])
        (self.root / 'work').mkdir()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)

    def test_checkpoint_accepts_only_empty_startup_directories_before_upper(self):
        import tarfile
        from layer_checkpoint import archive

        upper = self.root / 'upper'
        (self.root / 'lost+found').mkdir()
        (self.root / '.space-reserve').touch()
        for name in ('operation-output', 'operations', 'image-root', 'scratch'):
            (self.root / name).mkdir()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO())

        data = io.BytesIO()
        archive(upper, data, allow_uninitialized=True)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.getmembers(), [])

        scratch = self.root / 'scratch'
        (scratch / 'data').touch()
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)
        (scratch / 'data').unlink()
        scratch.rmdir()
        scratch.symlink_to('operations')
        with self.assertRaises(OSError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)
        scratch.unlink()
        reserve = self.root / '.space-reserve'
        reserve.unlink()
        reserve.symlink_to('operations')
        with self.assertRaises(FileNotFoundError):
            archive(upper, io.BytesIO(), allow_uninitialized=True)

    def test_delta_preserves_file_modes_links_and_extended_attributes(self):
        import os
        import tarfile
        from layer_checkpoint import archive

        content = self.root / 'file'
        content.write_bytes(b'delta')
        content.chmod(0o640)
        os.link(content, self.root / 'hard-link')
        (self.root / 'link').symlink_to('file')
        data = io.BytesIO()
        with (
            patch.object(os, 'listxattr', create=True, return_value=['user.demo']),
            patch.object(os, 'getxattr', create=True, return_value=b'value'),
        ):
            archive(self.root, data)
        data.seek(0)
        with tarfile.open(fileobj=data) as tar:
            self.assertEqual(tar.extractfile('./file').read(), b'delta')
            self.assertEqual(tar.getmember('./file').mode, 0o640)
            self.assertTrue(tar.getmember('./hard-link').islnk())
            self.assertEqual(tar.getmember('./link').linkname, 'file')
            self.assertEqual(
                tar.getmember('./file').pax_headers['AIDASH.xattr.user.demo'], 'dmFsdWU='
            )

    def test_checkpoint_serializes_whiteout_device_identity_without_opening_it(self):
        import os
        import tarfile
        from layer_checkpoint import archive

        whiteout = self.root / 'removed'
        whiteout.touch()
        from types import SimpleNamespace
        import stat
        original = os.stat

        def info(path, *args, **kwargs):
            entry = original(path, *args, **kwargs)
            if path == 'removed' and 'dir_fd' in kwargs:
                return SimpleNamespace(st_mode=stat.S_IFCHR, st_uid=entry.st_uid, st_gid=entry.st_gid,
                                       st_mtime=entry.st_mtime, st_ctime_ns=entry.st_ctime_ns,
                                       st_dev=entry.st_dev, st_ino=entry.st_ino, st_size=0, st_rdev=0)
            return entry

        output = io.BytesIO()
        with (
            patch.object(os, 'stat', side_effect=info),
            patch.object(os, 'listxattr', create=True, return_value=[]) as attrs,
        ):
            archive(self.root, output)
        output.seek(0)
        with tarfile.open(fileobj=output) as tar:
            self.assertEqual(attrs.call_count, 1)  # Only the upper directory was opened.
            deletion = tar.getmember('./removed')
            self.assertTrue(deletion.ischr())
            self.assertEqual((deletion.devmajor, deletion.devminor), (0, 0))

    def test_only_unpinned_space_packages_are_evicted_before_immutable_lowers(self):
        from node_cache import CacheFull
        from task_layer import EMPTY_MANIFEST

        pods = self.root / 'kubelet'
        pods.mkdir()
        cache = NodeCache(self.root / 'cache', 100, pods)
        sizes = {}

        def allocated(path, *_):
            return sizes.get(str(path), 10)

        self.replace('node_cache.allocated_bytes', allocated)
        lower = cache.install('images/' + sha(b'image') + '/rootfs', lambda _: None, set())

        def pin():
            space, uid = str(uuid4()), str(uuid4())
            (pods / uid).mkdir()
            cache.pin(dict(uid=uid, space=space, source='imageVolume', version=EMPTY_MANIFEST))
            return pods / uid, cache.root / 'packages' / space / 'data'

        pod_a, packages_a = pin()
        pod_b, packages_b = pin()
        sizes[str(packages_a)] = 40
        sizes[str(packages_b)] = 60
        with self.assertRaises(CacheFull):
            cache.reserve(20, {str(lower.relative_to(cache.root))})
        self.assertTrue(packages_a.exists() and packages_b.exists())
        pod_a.rmdir()
        cache.reserve(20, set())
        self.assertFalse(packages_a.exists())
        self.assertTrue(packages_b.is_dir() and lower.is_dir())
        self.assertTrue(pod_b.is_dir())

    def test_package_mount_is_scoped_to_space_and_both_lowers_are_read_only(self):
        from task_pods import configure_task_pod
        from pod_base import image_environment

        for pooled in (False, True):
            task = binding()
            if pooled:
                task.update(task_id=None, task_generation=None)
            pod = {
                'metadata': {'labels': {}},
                'spec': {
                    'volumes': [{'name': 'scratch', 'persistentVolumeClaim': {}}],
                    'containers': [{'env': [], 'securityContext': {}, 'volumeMounts': []}],
                },
            }
            configure_task_pod(
                {'metadata': {}},
                pod,
                {'image': 'repo@sha256:' + sha(b'image')},
                task,
                {'resolved_image_source': 'nodeCache', 'node_cache': '/cache'},
            )
            volumes = {v['name']: v for v in pod['spec']['volumes']}
            mounts = {m['name']: m for m in pod['spec']['containers'][0]['volumeMounts']}
            self.assertEqual(
                volumes['package-cache']['hostPath']['path'],
                '/cache/packages/' + task['scratch_space_id'],
            )
            self.assertFalse(mounts['package-cache'].get('readOnly', False))
            for lower in ('space-base', 'task-image'):
                self.assertTrue(mounts[lower]['readOnly'])
        (self.root / 'environment.json').write_text('{}')
        with patch.dict('os.environ', AIDASH_POD_PLACEMENT='{}'):
            actual = image_environment(self.root / 'rootfs')
        for key in (
            'PIP_CACHE_DIR',
            'UV_CACHE_DIR',
            'npm_config_cache',
            'YARN_CACHE_FOLDER',
            'npm_config_store_dir',
            'GOMODCACHE',
        ):
            self.assertTrue(actual[key].startswith('/var/cache/aidash-packages/'))
        self.assertEqual(actual['CARGO_HOME'], '/var/lib/aidash-cargo')


class TaskLayerFoldTests(TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def test_prune_before_first_start_is_a_noop_only_for_an_empty_receipt_and_layer(self):
        from layer_checkpoint import prune_layer

        (self.root / 'lost+found').mkdir()
        prune_layer(self.root, io.BytesIO(b'{}'))
        (self.root / 'scratch').mkdir()
        prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertEqual({p.name for p in self.root.iterdir()}, {'lost+found', 'scratch'})
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{"shared/file":"digest"}'))

        (self.root / 'scratch/data').write_bytes(b'keep')
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertEqual((self.root / 'scratch/data').read_bytes(), b'keep')
        (self.root / 'scratch/data').unlink()
        (self.root / 'inherited').mkdir()
        with self.assertRaises(FileNotFoundError):
            prune_layer(self.root, io.BytesIO(b'{}'))
        self.assertTrue((self.root / 'inherited').is_dir())

    def test_prune_uses_completion_content_and_keeps_private_and_system_data(self):
        from layer_checkpoint import prune_layer
        files = {
            'work/shared/accepted': b'published', 'work/shared/edited': b'later',
            'work/shared/touched': b'published', 'work/shared/conflict': b'mine', 'work/threads/t/ignored': b'private',
            'work/threads/t/build/object': b'regenerable', 'etc/tool': b'installed',
            'home/agent/.cache/entry': b'regenerable',
        }
        for name, data in files.items():
            path = self.root / 'upper' / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        receipt = {'shared/accepted': {'digest': sha(b'published'),
                                       'ctime_ns': (self.root / 'upper/work/shared/accepted').stat().st_ctime_ns},
                   'shared/touched': {'digest': sha(b'published'), 'ctime_ns': 1},
                   'shared/edited': sha(b'earlier')}
        for _ in range(2):
            prune_layer(self.root, io.BytesIO(json.dumps(receipt).encode()))
        for name, data in files.items():
            path = self.root / 'upper' / name
            if name in ('work/shared/accepted', 'work/threads/t/build/object', 'home/agent/.cache/entry'):
                self.assertFalse(path.exists())
            else:
                self.assertEqual(path.read_bytes(), data)

    def test_parent_patch_replay_preserves_later_edits(self):
        from task_layer import apply_patch
        cache, volume, work = [self.root / path for path in ('cache', 'volume', 'merged')]
        volume.mkdir()
        work.mkdir()
        (work / 'removed').touch()
        existing = work / 'executable'
        existing.touch(mode=0o750)
        data = b'child result'
        content = sha(data)
        version = {'id': str(uuid4()), 'digest': sha(b'patch')}
        source = cache / version['digest'] / 'work'
        (source / 'files').mkdir(parents=True)
        (source / 'files' / content).write_bytes(data)
        (source / 'paths.json').write_text(json.dumps({'threads/t/new': content, 'executable': content, 'removed': None}))
        apply_patch(volume, work, cache, version)
        output = work / 'threads/t/new'
        self.assertEqual(output.read_bytes(), data)
        self.assertFalse((work / 'removed').exists())
        self.assertEqual(existing.stat().st_mode & 0o777, 0o750)
        output.write_bytes(b'parent edit')
        apply_patch(volume, work, cache, version)
        self.assertEqual(output.read_bytes(), b'parent edit')

    def test_child_keeps_frozen_system_files_and_uses_its_pinned_work_manifest(self):
        import os
        from task_layer import inherited_lower
        cache, volume = self.root / 'cache', self.root / 'volume'
        volume.mkdir()
        base, inherited = sha(b'base'), sha(b'parent snapshot')
        source = cache / inherited / 'work'
        (source / 'files').mkdir(parents=True)
        (cache / base / 'work').mkdir(parents=True)
        data = b'frozen system'
        content = sha(data)
        (source / 'files' / content).write_bytes(data)
        (cache / base / 'work' / 'readme').write_bytes(b'current work')
        meta = dict(mode=0o640, uid=os.getuid(), gid=os.getgid(), mtime=12, xattrs={})
        layout = {
            'etc/setting': dict(meta, kind='file', digest=content),
            'work': dict(meta, kind='opaque', mode=0o750),
            'work/readme': dict(meta, kind='file', digest=content),
        }
        (source / 'layout.json').write_text(json.dumps(layout))
        (cache / base / 'work/new').write_bytes(b'rebased')
        image = self.root / 'image'
        (image / 'work').mkdir(parents=True)
        (image / 'work/image-only').touch()
        with patch('task_layer.os.mknod', create=True) as whiteout:
            result = inherited_lower(volume, cache, {'digest': inherited}, base, image, 'pinned-image')
        self.assertEqual(whiteout.call_count, 1)
        self.assertEqual(whiteout.call_args.args[0].name, 'image-only')
        self.assertEqual((result / 'work/new').read_bytes(), b'rebased')
        self.assertEqual((result / 'etc/setting').read_bytes(), data)
        self.assertEqual((result / 'work/readme').read_bytes(), b'current work')
        self.assertEqual((result / 'etc/setting').stat().st_mode & 0o777, 0o640)


class MissingTaskLayerTests(TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)

    def _pvc(self, b, *, uid='pvc-uid-1', volume_name='pv-1', phase='Bound', labels=None):
        claim = {
            'metadata': {
                'name': 'task-layer-' + b['layer_id'],
                'uid': uid,
                'labels': {
                    'aidash.run/task-layer': b['layer_id'],
                    'aidash.run/scratch-space': b['scratch_space_id'],
                } if labels is None else labels,
            },
            'status': {'phase': phase},
            'spec': {'resources': {'requests': {'storage': str(5 << 30)}}},
        }
        if volume_name is not None:
            claim['spec']['volumeName'] = volume_name
        return claim

    def _pv(self, *, name='pv-1', uid='pv-uid-1', claim_uid='pvc-uid-1', local=True):
        spec = {'claimRef': {'uid': claim_uid}}
        if local:
            spec['local'] = {'path': '/volume'}
        else:
            spec['csi'] = {'driver': 'network.csi.test'}
        return {'kind': 'PersistentVolume', 'metadata': {'name': name, 'uid': uid}, 'spec': spec}

    def _controller(self, manager, b, *, pvc=None, pv=None, pod=None, owners=None, kube_side_effect=None):
        from execution_pod import ExecutionPodController
        from unittest.mock import Mock

        key = allocation_key(b)
        journal = manager.root / b['pod_id'] / key
        journal.mkdir(parents=True, exist_ok=True)
        backend = Mock(root=journal, binding=b, runner=SimpleNamespace(task_pods=manager), command=['kubectl'], environment={})
        backend.kube_json.side_effect = (
            kube_side_effect if kube_side_effect is not None else (lambda *_: {'items': owners or []})
        )
        config = dict(
            namespace='sandbox',
            runtime_class='gvisor',
            resolved_image_source='imageVolume',
            helper_image='helper@sha256:' + 'b' * 64,
            claim_name='task-layer-' + b['layer_id'],
        )
        controller = ExecutionPodController(backend, config, admitted=True)

        def get(kind, name):
            if kind == 'pvc':
                return pvc() if callable(pvc) else pvc
            if kind == 'pv':
                return pv(name) if callable(pv) else pv
            if kind == 'pod':
                return pod(name) if callable(pod) else pod
            return None

        controller._get = get
        return controller

    def test_prune_confirm_missing_rechecks_fences_and_refuses_present_pvc(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint

        manager = TaskPods(FakeKube(self.root))
        b = binding()
        calls = []

        # Missing PVC, only unrelated Pods on other claims -> typed layer_gone
        unrelated = {'metadata': {'name': 'other'}, 'spec': {'volumes': [{'persistentVolumeClaim': {'claimName': 'other-claim'}}]}}
        ctrl = self._controller(manager, b, pvc=None, owners=[unrelated])
        ctrl.backend.kube.side_effect = lambda *a, **kw: calls.append(a)
        manager.controller = lambda _: ctrl
        with self.assertRaises(ExecutionPodError) as missing:
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(missing.exception.code, 'layer_gone')
        self.assertEqual(calls, [])

        # confirm_missing must reject digest
        with self.assertRaises(ValueError):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, digest=sha(b'{}'), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        # Returned PVC (even same name or Pending or original) -> error, no mutation
        for returned in (self._pvc(b), self._pvc(b, volume_name=None, phase='Pending')):
            ctrl_present = self._controller(manager, b, pvc=returned, pv=self._pv())
            ctrl_present.backend.kube.side_effect = lambda *a, **kw: calls.append(a)
            manager.controller = lambda _, controller=ctrl_present: controller
            with self.assertRaises(ExecutionPodError) as present:
                manager.request(
                    b['task_id'], '/v2/layer/prune',
                    dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                    checkpoint,
                )
            self.assertEqual(present.exception.code, 'layer_present')
            self.assertEqual(calls, [])

        # Unlabeled older-generation reader Pod referencing claimName blocks confirm_missing
        old_reader = {
            'metadata': {'name': 'layer-read-old', 'labels': {'aidash.run/checkpoint': str(uuid4())}},
            'spec': {'volumes': [{'name': 'layer', 'persistentVolumeClaim': {'claimName': 'task-layer-' + b['layer_id']}}]},
        }
        ctrl_reader = self._controller(manager, b, pvc=None, owners=[old_reader])
        manager.controller = lambda _: ctrl_reader
        with self.assertRaisesRegex(ValueError, 'Pod or reader'):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        # Partial Pod list fails closed
        ctrl_partial = self._controller(
            manager, b, pvc=None,
            kube_side_effect=lambda *_: {'items': [], 'metadata': {'continue': 'tok'}},
        )
        manager.controller = lambda _: ctrl_partial
        with self.assertRaisesRegex(RuntimeError, 'incomplete'):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        # Active execution writer (either current pod or task-layer owner pod) blocks confirm_missing
        ctrl_pod = self._controller(manager, b, pvc=None, pod={'metadata': {'name': 'live'}})
        manager.controller = lambda _: ctrl_pod
        with self.assertRaisesRegex(ValueError, 'stop before pruning'):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        ctrl_owner = self._controller(
            manager, b, pvc=None,
            owners=[{'metadata': {'name': 'old-writer', 'labels': {'aidash.run/task-layer': b['layer_id']}}}],
        )
        manager.controller = lambda _: ctrl_owner
        with self.assertRaisesRegex(ValueError, 'Pod or reader'):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, confirm_missing=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

    def test_normal_prune_fences_wrong_identity(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint

        manager = TaskPods(FakeKube(self.root))
        b = binding()
        pv = self._pv()
        calls = []
        staging = manager.staging(b)
        staging.mkdir(parents=True, exist_ok=True)
        receipt = b'{}'
        (staging / sha(receipt)).write_bytes(receipt)

        def prune(controller):
            manager.controller = lambda _: controller
            return manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, digest=sha(receipt), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        # A labelled claim bound to its own volume is the identity: no Runner record is read or written.
        ctrl = self._controller(manager, b, pvc=self._pvc(b), pv=pv)
        with patch('layer_checkpoint.archive_command', wraps=__import__('layer_checkpoint').archive_command), \
             patch('layer_checkpoint.subprocess.run', return_value=SimpleNamespace(returncode=0, stdout=b'{"bytes":0}')):
            ctrl.backend.kube.return_value = SimpleNamespace(returncode=0, stdout=b'')
            self.assertEqual(prune(ctrl), {'bytes': 0})
        self.assertFalse((manager.root / b['pod_id'] / 'claim.json').exists())

        # The claim may have advanced by the time the writable reader checks it.
        newer = self._pvc(b)
        newer['metadata']['labels']['aidash.run/task-generation'] = '2'
        successor = self._controller(manager, b, pvc=newer, pv=pv)
        with patch('layer_checkpoint.subprocess.run', return_value=SimpleNamespace(stdout=b'{"bytes":0}')):
            with self.assertRaises(ExecutionPodError) as stale:
                prune(successor)
        self.assertEqual(stale.exception.detail['reason'], 'claim_newer_task')
        successor.backend.kube.assert_not_called()

        # A volume bound to another claim, or a claim of another Layer, is refused before any mount.
        for wrong in (
            self._controller(manager, b, pvc=self._pvc(b), pv=self._pv(claim_uid='wrong-uid')),
            self._controller(manager, b, pv=pv, pvc=self._pvc(b, labels={
                'aidash.run/task-layer': str(uuid4()), 'aidash.run/scratch-space': b['scratch_space_id']})),
        ):
            wrong.backend.kube.side_effect = lambda *a, **kw: calls.append(a)
            with self.assertRaises(ExecutionPodError) as refused:
                prune(wrong)
            self.assertEqual(refused.exception.code, 'unconfirmed_layer_volume')
        self.assertEqual(calls, [])

    def test_never_bound_depends_only_on_the_claim(self):
        from layer_checkpoint import never_bound

        b = binding()
        backend = SimpleNamespace(binding=b)
        pending = self._pvc(b, uid='new-pending', volume_name=None, phase='Pending')
        self.assertTrue(never_bound(backend, pending))
        # Kubernetes marks a claim that once bound; the Runner keeps no record of its own (#1731).
        meta = pending['metadata']
        for changed in (
            dict(pending, status={'phase': 'Lost'}),
            dict(pending, spec=dict(pending['spec'], volumeName='pv-1')),
            dict(pending, metadata=dict(meta, annotations={'pv.kubernetes.io/bind-completed': 'yes'})),
            dict(pending, metadata=dict(meta, deletionTimestamp='2026-12-14T09:00:00Z')),
            dict(pending, metadata=dict(meta, labels=dict(meta['labels'], **{'aidash.run/task-layer': str(uuid4())}))),
        ):
            with self.subTest(claim=changed):
                self.assertFalse(never_bound(backend, changed))

    def test_http_routes_stream_checkpoints_and_refuse_removed_reads(self):
        import http.client
        import threading
        from http.server import ThreadingHTTPServer
        from handler_fixture import Handler
        from layer_checkpoint import empty_archive

        manager = TaskPods(FakeKube(self.root))
        b = binding()
        held = {'claim': None}
        ctrl = self._controller(manager, b, pvc=lambda: held['claim'])
        manager.controller = lambda _: ctrl

        class TestHandler(Handler):
            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(('127.0.0.1', 0), TestHandler)
        server.runner = SimpleNamespace(
            task_pods=manager,
            token='t' * 32,
        )
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def post(subpath, body):
            conn = http.client.HTTPConnection('127.0.0.1', server.server_port)
            conn.request(
                'POST', f"/v3/tasks/{b['task_id']}/{subpath}",
                json.dumps(dict(body, placement=b, lease_expires_at=int(time.time()) + 25)),
                {'Authorization': 'Bearer ' + 't' * 32},
            )
            resp = conn.getresponse()
            payload = resp.read()
            headers = dict(resp.getheaders())
            conn.close()
            return resp.status, headers, payload

        checkpoint = {'checkpoint': {'of': 'stint', 'id': str(uuid4())}}
        try:
            st, _, gone = post('layer/checkpoint', checkpoint)
            self.assertEqual((st, json.loads(gone)['code']), (409, 'layer_gone'))
            # The archive is the response body, chunked as it is read (#1731).
            held['claim'] = self._pvc(b, volume_name=None, phase='Pending')
            st, headers, body = post('layer/checkpoint', checkpoint)
            self.assertEqual(st, 200)
            self.assertEqual(headers['Content-Type'], 'application/x-tar')
            self.assertEqual(headers['Transfer-Encoding'], 'chunked')
            self.assertEqual(body, empty_archive())
            st, _, _ = post('layer/checkpoint', dict(checkpoint, inspect_only=True))
            self.assertEqual(st, 400)
            for removed in ('layer/read', 'layer/manifest', 'layer/prior'):
                st, _, _ = post(removed, {'stint_id': str(uuid4()), 'offset': 0, 'limit': 64})
                self.assertEqual(st, 404, removed)
            held['claim'] = None
            st, _, gone = post('layer/prune', {'confirm_missing': True})
            self.assertEqual((st, json.loads(gone)['code']), (409, 'layer_gone'))
        finally:
            server.shutdown()
            server.server_close()
            thread.join()

    def test_normal_ensure_records_nothing_and_normal_prune_accepts_original(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint

        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        b = binding()
        pvc = cluster.put('claims', self._pvc(b))
        pv = self._pv()
        pod = {'metadata': {'uid': 'pod-uid-1'}, 'spec': {'nodeName': 'node-1'}}
        ctrl = self._controller(manager, b, pvc=pvc, pv=pv, pod=None)
        ctrl.backend.kube.return_value = SimpleNamespace(returncode=0, stdout=b'')

        def admit(*_):
            ctrl._get = lambda kind, _name: pod if kind == 'pod' else (pvc if kind == 'pvc' else pv)

        ctrl._admit_pod = admit
        ctrl._verify_running_pod = lambda *_: 'pod-uid-1'
        ctrl._pod_receipt = lambda *_: {'ready': True}
        manager.controller = lambda _: ctrl
        settings = dict(
            scratch_space_id=b['scratch_space_id'],
            placement=b,
            image='guest@sha256:' + 'a' * 64,
            cpu=1,
            memory_bytes=2 << 30,
            capacity_bytes=5 << 30,
            docker_enabled=False,
        )
        with patch('task_pods.prepare_node_cache'):
            res = manager.request(
                b['task_id'], '/v2/pods/ensure',
                dict(settings, claim_uid='pvc-uid-1', lease_expires_at=int(time.time()) + 25),
                lambda c, _p, s: c.ensure(s),
            )
        self.assertTrue(res['ready'])
        # The claim carries the placement's labels; no claim identity file is written (#1731).
        self.assertFalse((manager.root / b['pod_id'] / 'claim.json').exists())
        self.assertEqual(pvc['metadata']['labels']['aidash.run/pod'], b['pod_id'])

        # Now the Pod stops; a normal prune accepts the original claim.
        ctrl_stopped = self._controller(manager, b, pvc=pvc, pv=pv, pod=None)
        manager.controller = lambda _: ctrl_stopped
        staging = manager.staging(b)
        staging.mkdir(parents=True, exist_ok=True)
        receipt = b'{}'
        (staging / sha(receipt)).write_bytes(receipt)
        with patch('layer_checkpoint.archive_command', wraps=__import__('layer_checkpoint').archive_command) as ac, \
             patch('layer_checkpoint.subprocess.run', return_value=SimpleNamespace(returncode=0, stdout=b'{"bytes":0}')):
            ctrl_stopped.backend.kube.return_value = SimpleNamespace(returncode=0, stdout=b'')
            pruned = manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, digest=sha(receipt), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(pruned, {'bytes': 0})
        ac.assert_called_once()

        # A claim swapped under the Layer's name is refused when the server names the original.
        cluster.put('claims', self._pvc(b, uid='pvc-uid-2'))
        ctrl_wrong = self._controller(manager, b, pvc=self._pvc(b, uid='pvc-uid-2'), pv=self._pv(claim_uid='pvc-uid-2'), pod=None)
        manager.controller = lambda _: ctrl_wrong
        with self.assertRaises(ExecutionPodError) as err:
            manager.request(
                b['task_id'], '/v2/pods/ensure',
                dict(settings, claim_uid='pvc-uid-1', lease_expires_at=int(time.time()) + 25),
                lambda c, _p, s: c.ensure(s),
            )
        self.assertEqual(err.exception.code, 'layer_gone')
        ctrl_wrong.backend.kube.assert_not_called()

    def test_checkpoint_and_release_fail_closed_on_probe_errors(self):
        from layer_checkpoint import checkpoint

        cluster = FakeKube(self.root)
        manager = TaskPods(cluster)
        b = binding()
        claim = cluster.claim(b)
        real_kube = cluster.kube
        fail_kind = {'target': None}

        def failing_kube(arguments, *args, check=True, **kwargs):
            if len(arguments) >= 2 and arguments[0] == 'get' and arguments[1] == fail_kind['target']:
                raise RuntimeError('apiserver unreachable')
            return real_kube(arguments, *args, check=check, **kwargs)

        with patch.object(cluster, 'kube', failing_kube):
            # Checkpoint fails closed when reading PVC or PV fails (never layer_gone or empty_archive).
            for target in ('pvc', 'pv'):
                fail_kind['target'] = target
                with self.subTest(op='checkpoint', target=target), self.assertRaisesRegex(RuntimeError, 'apiserver unreachable'):
                    manager.request(
                        b['task_id'], '/v2/layer/checkpoint',
                        dict(placement=b, checkpoint={'of': 'stint', 'id': str(uuid4())},
                             lease_expires_at=int(time.time()) + 25),
                        checkpoint,
                    )
            # Release fails closed when listing PVCs or reading PV fails (never gone=True and claim stays).
            for target in ('pvc', 'pv'):
                fail_kind['target'] = target
                with self.subTest(op='release', target=target), self.assertRaisesRegex(RuntimeError, 'apiserver unreachable'):
                    manager.request(
                        b['task_id'], '/v2/layer/release',
                        dict(placement=b, claim_uid=claim['metadata']['uid'],
                             lease_expires_at=int(time.time()) + 25),
                        None,
                    )
        self.assertIn(claim['metadata']['name'], cluster.claims)
