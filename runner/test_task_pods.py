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
        config = dict(image_source=setting, helper_image='helper', runtime_class='runsc')
        assert select_image_source(runner, config) == expected
        assert runner.created == runner.deleted == bool(phase)
        if phase == 'Failed':
            with self.assertRaises(RuntimeError):
                select_image_source(runner, dict(config, image_source='imageVolume'))

    def test_controller_refuses_stale_task_and_pod_before_dispatch(self):
        from execution_pod import ExecutionPodError

        task = binding()
        local_root = self.root / 'controller'
        local_root.mkdir()
        controller = SimpleNamespace(
            backend=SimpleNamespace(root=local_root), stop=lambda *_args, **_: None
        )
        runner = SimpleNamespace(root=self.root)
        manager = TaskPods(runner)
        manager.controller = lambda _: controller

        def dispatch(_controller, _path, body):
            assert body['scratch_space_id'] == allocation_key(body['placement'])
            return {}

        manager.request(
            task['task_id'],
            '/v2/pods/ensure',
            {'placement': task, 'lease_expires_at': int(time.time()) + 30},
            dispatch,
        )
        changed = dict(task, pod_generation=2, task_generation=2)
        manager.request(
            task['task_id'],
            '/v2/pods/ensure',
            {'placement': changed, 'lease_expires_at': int(time.time()) + 30},
            dispatch,
        )
        for bad in [
            task,
            dict(changed, task_generation=1),
            dict(changed, scratch_space_id=str(uuid4())),
        ]:
            with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
                manager.request(
                    task['task_id'],
                    '/v2/commands/submit',
                    {'placement': bad, 'lease_expires_at': int(time.time()) + 30},
                    dispatch,
                )
        for wrong in (
            dict(changed, pod_generation=3),
            dict(changed, pod_generation=3, task_generation=3, task_id=str(uuid4())),
        ):
            with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
                manager.request(
                    wrong['task_id'],
                    '/v2/pods/ensure',
                    {'placement': wrong, 'lease_expires_at': int(time.time()) + 30},
                    dispatch,
                )
        with self.assertRaises(ValueError):
            placement(changed, str(uuid4()))

    def test_expand_layer_preserves_claim_and_generation(self):
        from execution_pod import ExecutionPodError
        from unittest.mock import Mock

        original = dict(binding(), capacity=dict(cpu_millis=1000, memory_bytes=2 << 30, storage_bytes=1 << 30))
        grown = dict(original, capacity=dict(original['capacity'], storage_bytes=2 << 30))
        controller = Mock(backend=SimpleNamespace(root=self.root / 'controller'))
        dispatch = Mock(return_value={})
        runner = SimpleNamespace(root=self.root)

        def send(value, path='/v2/pods/ensure', lease=25):
            # Reopen the journal to exercise recovery between calls.
            manager = TaskPods(runner)
            manager.controller = Mock(return_value=controller)
            body = dict(placement=value, lease_expires_at=int(time.time()) + lease)
            if path == '/v2/pods/ensure':
                body['capacity_bytes'] = value['capacity']['storage_bytes']
            manager.request(value['task_id'], path, body, dispatch)
            manager.controller.assert_called_once_with(original)

        send(original)
        (self.root / 'task-pods' / original['pod_id'] / allocation_key(original)).mkdir()
        with self.assertRaises(ExecutionPodError):
            send(grown, '/v2/commands/submit')
        with self.assertRaises(ExecutionPodError):
            send(grown, lease=-5)
        send(original)
        send(grown)
        request = dispatch.call_args.args[2]
        self.assertEqual(request['capacity_bytes'], 2 << 30)
        self.assertEqual(request['placement'], original)
        send(grown, '/v2/commands/submit')
        for changed in (original, dict(grown, capacity=dict(grown['capacity'], cpu_millis=2000)),
                        dict(grown, task_id=str(uuid4())), dict(grown, layer_id=str(uuid4()))):
            with self.assertRaises(ExecutionPodError):
                send(changed)
        controller.stop.assert_not_called()
        self.assertEqual(dispatch.call_count, 4)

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

    def quiesce_manager(self):
        stopped = []
        local_root = self.root / 'controller'
        local_root.mkdir()
        controller = SimpleNamespace(
            backend=SimpleNamespace(root=local_root),
            stop=lambda key, **kwargs: stopped.append((key, kwargs)),
        )
        manager = TaskPods(SimpleNamespace(root=self.root))
        manager.controller = lambda _: controller
        manager.forget = lambda _: None
        return manager, stopped

    def send(self, manager, route, task, **body):
        return manager.request(
            task['task_id'],
            route,
            {'placement': task, 'lease_expires_at': int(time.time()) + 30, **body},
            lambda _controller, _path, _body: {'quiescent': True},
        )

    def test_verified_successor_can_inspect_before_adopting_an_ended_layer(self):
        from execution_pod import ExecutionPodError

        old = binding()
        manager, stopped = self.quiesce_manager()
        self.send(manager, '/v2/pods/ensure', old)
        marker = manager.root / old['pod_id'] / 'placement.json'
        before = marker.read_bytes()
        successor = dict(old, task_id=str(uuid4()), pod_generation=3, task_generation=3)
        deadline = int(time.time()) + 30
        owner = dict(
            fence={k: successor[k] for k in ('pod_id', 'pod_generation', 'task_id', 'task_generation')},
            layer_id=old['layer_id'], scratch_space_id=old['scratch_space_id'], expires_at=deadline,
        )
        request = dict(
            placement=successor, confirmed_layer_owner=owner, lease_expires_at=deadline,
            inspect_only=True, stint_id=str(uuid4()),
        )
        inspected = []

        def inspect(controller, route, body):
            self.assertNotIn('confirmed_layer_owner', body)
            self.assertTrue(body['inspect_only'])
            inspected.append(body['stint_id'])
            return {'claim': 'missing'}

        def call(**changes):
            return manager.request(
                successor['task_id'], '/v2/layer/checkpoint', dict(request, **changes), inspect,
            )

        # An older checkpoint handler must never interpret inspection as capture.
        with patch('layer_checkpoint.inspect_archive_state', None, create=True):
            with self.assertRaises((ValueError, ExecutionPodError)):
                call()
        with patch('layer_checkpoint.inspect_archive_state', create=True):
            for changes in (
                dict(confirmed_layer_owner=None), dict(confirmed_layer_owner=dict(owner, expires_at=1)),
                dict(confirmed_layer_owner=dict(owner, layer_id=str(uuid4()))),
                dict(confirmed_layer_owner=dict(owner, scratch_space_id=str(uuid4()))),
                dict(confirmed_layer_owner=dict(owner, fence={})), dict(snapshot=True),
                dict(inspect_only=1), dict(lease_expires_at=1, confirmed_layer_owner=dict(owner, expires_at=1)),
            ):
                with self.subTest(changes=changes), self.assertRaises((ValueError, ExecutionPodError)):
                    call(**changes)
            self.assertEqual(call(), {'claim': 'missing'})

        self.assertEqual(inspected, [request['stint_id']])
        archive = dict(request)
        del archive['inspect_only']

        def dispatch(controller, route, body):
            self.assertNotIn('confirmed_layer_owner', body)
            self.assertEqual(body['stint_id'], request['stint_id'])
            return route

        for route in ('/v2/layer/read', '/v2/layer/release'):
            for invalid in (None, dict(owner, fence={}), dict(owner, expires_at=1)):
                with self.subTest(route=route, invalid=invalid), self.assertRaises(ExecutionPodError):
                    manager.request(successor['task_id'], route,
                                    dict(archive, confirmed_layer_owner=invalid), dispatch)
            self.assertEqual(manager.request(successor['task_id'], route, archive.copy(), dispatch), route)
            self.assertEqual(marker.read_bytes(), before)
        self.assertEqual(marker.read_bytes(), before)
        self.assertEqual(stopped, [])

    def test_handover_requires_verified_ownership_and_an_adopting_route(self):
        from execution_pod import ExecutionPodError

        original = binding()
        manager, stopped = self.quiesce_manager()
        self.send(manager, '/v2/pods/ensure', original)
        successor = dict(original, task_id=str(uuid4()), pod_generation=3, task_generation=3)
        deadline = int(time.time()) + 30

        def send(task, path='/v2/layer/checkpoint', expires=deadline, **changes):
            owner = dict(
                fence={k: task[k] for k in ('pod_id', 'pod_generation', 'task_id', 'task_generation')},
                layer_id=task['layer_id'], scratch_space_id=task['scratch_space_id'], expires_at=expires,
            )
            owner.update(changes)
            return self.send(manager, path, task, lease_expires_at=expires, confirmed_layer_owner=owner)

        for invalid in (
            dict(successor, task_generation=1), dict(successor, pod_generation=1),
            dict(successor, layer_id=str(uuid4())), dict(successor, scratch_space_id=str(uuid4())),
        ):
            with self.subTest(placement=invalid), self.assertRaises(ExecutionPodError):
                send(invalid)
        for changes in (
            dict(path='/v2/layer/read', fence={}), dict(path='/v2/layer/release', fence={}),
            dict(path='/v2/layer/manifest'), dict(path='/v2/files/write'),
            dict(fence={}), dict(expires=1), dict(expires_at=1), dict(layer_id=str(uuid4())),
        ):
            with self.subTest(changes=changes), self.assertRaises(ExecutionPodError):
                send(successor, **changes)
        self.assertEqual(stopped, [])
        self.assertEqual(send(successor), {'quiescent': True})
        self.assertEqual(stopped, [(allocation_key(original), {'reason': 'pod_lost'})])
        marker = self.root / 'task-pods' / original['pod_id'] / 'placement.json'
        self.assertEqual(json.loads(marker.read_bytes()), successor)
        with self.assertRaises(ExecutionPodError):
            send(original)
        self.assertEqual(json.loads(marker.read_bytes()), successor)

    def test_quiesce_adopts_a_newer_placement_of_the_same_layer_and_stops_the_old_pod(self):
        task = binding()
        manager, stopped = self.quiesce_manager()
        self.send(manager, '/v2/pods/ensure', task)
        newer = dict(task, pod_generation=2, task_generation=2)
        self.assertEqual(self.send(manager, '/v2/layer/quiesce', newer), {'quiescent': True})
        self.assertEqual(
            stopped, [(allocation_key(task), {'reason': 'pod_lost'})]
        )
        marker = json.loads((self.root / 'task-pods' / task['pod_id'] / 'placement.json').read_bytes())
        self.assertEqual(marker['pod_generation'], 2)
        self.assertEqual(marker['task_generation'], 2)

    def test_quiesce_still_refuses_other_layers_and_older_or_equal_generations(self):
        from execution_pod import ExecutionPodError

        task = binding()
        manager, stopped = self.quiesce_manager()
        newer = dict(task, pod_generation=2, task_generation=2)
        self.send(manager, '/v2/pods/ensure', newer)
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
        from runner_journal import save
        from task_pods import pod_identity
        from pod_base import claim_task

        task = binding()
        task['layer_id'] = task['pod_id']
        empty = dict(task, task_id=None, task_generation=None)
        runner = SimpleNamespace(root=self.root)
        manager = TaskPods(runner)
        folder = manager.root / task['pod_id']
        folder.mkdir()
        save(folder / 'placement.json', empty)
        assert allocation_key(task) == allocation_key(empty)
        assert pod_identity(task) == pod_identity(empty)
        controller = SimpleNamespace(backend=SimpleNamespace(root=folder))
        manager.controller = lambda _: controller
        manager.request(
            task['task_id'],
            '/v2/pods/ensure',
            {'placement': task, 'lease_expires_at': int(time.time()) + 30},
            lambda *_: {},
        )
        assert json.loads((folder / 'placement.json').read_bytes()) == task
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

    def test_lease_observation_is_bound_to_actual_pod_and_generation(self):
        from control import scratch_resource_name
        from runner_journal import save

        task = binding()
        stale = dict(task, pod_generation=2)

        def pod(b):
            return {
                'metadata': {
                    'uid': str(uuid4()),
                    'name': scratch_resource_name(allocation_key(b)),
                    'annotations': {'aidash.run/task-placement': json.dumps(b)},
                },
                'status': {'phase': 'Running', 'conditions': [{'type': 'Ready', 'status': 'True'}]},
            }

        runner = SimpleNamespace(
            root=self.root,
            kube_json=lambda _: {'items': [pod(task), pod(stale)]},
            execution_pods=SimpleNamespace(config={}),
        )
        manager = TaskPods(runner)
        folder = manager.root / task['pod_id']
        folder.mkdir()
        save(folder / 'placement.json', task)
        assert manager.renewals()['pods'] == [
            {'pod_id': task['pod_id'], 'generation': 1, 'ready': True}
        ]

    def test_replaced_uid_cannot_renew_the_same_server_generation(self):
        from task_pods import observe_uid

        uid = str(uuid4())
        self.assertTrue(observe_uid(self.root, uid))
        self.assertFalse(observe_uid(self.root, str(uuid4())))
        self.assertTrue(observe_uid(self.root, uid))

    def test_confirmed_pool_retirement_does_not_delete_twice(self):
        from execution_pod import ExecutionPodError
        from runner_journal import save
        from unittest.mock import Mock

        manager = TaskPods(SimpleNamespace(root=self.root))
        spare = dict(binding(), task_id=None, task_generation=None)
        folder = manager.root / spare['pod_id']
        folder.mkdir()
        save(folder / 'placement.json', spare)
        row = dict(pod_id=spare['pod_id'], scratch_space_id=spare['scratch_space_id'],
                   action='retire', generation=2)
        controller = Mock()
        manager.controller = lambda _: controller
        controller.delete.side_effect = [RuntimeError('unconfirmed'), None, RuntimeError('repeated')]
        with self.assertRaisesRegex(RuntimeError, 'unconfirmed'):
            manager.pool(row)
        self.assertEqual(manager.pool(row), {'retired': True})

        retry = TaskPods(SimpleNamespace(root=self.root))
        retry.controller = lambda _: controller
        self.assertEqual(retry.pool(row), {'retired': True})
        with self.assertRaises(ExecutionPodError):
            retry.pool(dict(row, scratch_space_id=str(uuid4())))
        with self.assertRaises(ExecutionPodError):
            retry.pool(dict(row, action='warm'))
        self.assertEqual(controller.delete.call_count, 2)

    def test_pool_retirement_fences_a_delayed_first_warm(self):
        from execution_pod import ExecutionPodError

        manager = TaskPods(SimpleNamespace(root=self.root))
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

    def test_storage_profile_follows_the_claim_volume(self):
        from layer_checkpoint import local_disk

        spec = {'claimRef': {'uid': 'claim'}, 'local': {'path': '/volume'}}
        controller = SimpleNamespace(config={}, _get=lambda *_: {'spec': spec})
        claim = {'spec': {'volumeName': 'local-volume'}, 'metadata': {'uid': 'claim'}}
        self.assertTrue(local_disk(controller, claim))
        del spec['local']
        spec['csi'] = {'driver': 'network.csi.test'}
        self.assertFalse(local_disk(controller, claim))
        spec['csi']['driver'] = 'topolvm.io'
        self.assertTrue(local_disk(controller, claim))
        controller.config['storage_profile'] = 'network'
        self.assertFalse(local_disk(controller, claim))

    def test_a_file_call_after_an_idle_stop_is_refused_until_the_new_generation_is_ensured(self):
        # #1376: the server places a new generation after the idle stop. A file call that names
        # it is refused before dispatch, so the caller can ensure the new Pod and send it again.
        from execution_pod import ExecutionPodError

        stopped = []
        controllers = {}

        def controller(row):
            key = allocation_key(row)
            if key not in controllers:
                root = self.root / key
                root.mkdir()
                controllers[key] = SimpleNamespace(
                    backend=SimpleNamespace(root=root),
                    stop=lambda space, reason: stopped.append((space, reason)),
                )
            return controllers[key]

        manager = TaskPods(SimpleNamespace(root=self.root))
        manager.controller = controller
        sent = []

        def dispatch(_controller, path, body):
            sent.append((path, body['scratch_space_id']))
            return {}

        def call(path, row):
            return manager.request(
                row['task_id'], path,
                {'placement': row, 'lease_expires_at': int(time.time()) + 30}, dispatch,
            )

        first = binding()
        call('/v2/pods/ensure', first)
        (controller(first).backend.root / 'stopped.json').write_text('{"reason":"pod_idle"}')
        second = dict(first, pod_generation=2, task_generation=2)
        with self.assertRaisesRegex(ExecutionPodError, 'placement has changed'):
            call('/v2/files/patch', second)
        self.assertEqual([path for path, _ in sent], ['/v2/pods/ensure'])
        call('/v2/pods/ensure', second)
        call('/v2/files/patch', second)
        self.assertEqual(stopped, [(allocation_key(first), 'pod_lost')])
        self.assertEqual(sent[-1], ('/v2/files/patch', allocation_key(second)))

    def test_thread_wipe_receipt_survives_idle_generation_and_is_scoped_to_one_request(self):
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        row = binding()
        folder = manager.root / row['pod_id']
        folder.mkdir()
        save(folder / 'placement.json', row)
        request = dict(
            placement=row,
            thread_id=str(uuid4()),
            wipe_ticket='123',
            lease_expires_at=int(time.time()) + 25,
            settings={'scratch_space_id': row['scratch_space_id']},
        )

        def send(route, dispatch):
            return manager.request(row['task_id'], '/v2/files/' + route, request, dispatch)

        self.assertFalse(send('clear-status', None))
        with patch.object(manager, 'controller', return_value=object()):
            self.assertEqual(send('clear-thread', lambda *_: {'cleared': True}), {'cleared': True})
        request['placement'] = dict(row, pod_generation=2, task_generation=2)
        self.assertTrue(send('clear-status', None))
        request['wipe_ticket'] = '124'
        self.assertFalse(send('clear-status', None))

    def test_checkpoint_before_the_first_ensure_has_no_local_archive(self):
        from unittest.mock import Mock

        manager = TaskPods(SimpleNamespace(root=self.root))
        row = binding()
        request = dict(
            placement=row, stint_id=str(uuid4()), lease_expires_at=int(time.time()) + 25
        )
        controller = Mock(config={'claim_name': 'task-layer-' + row['layer_id']})
        controller._get.return_value = None
        dispatch = Mock(return_value={'local': True})
        with patch.object(manager, 'controller', return_value=controller):
            reply = manager.request(row['task_id'], '/v2/layer/checkpoint', request, dispatch)
            self.assertEqual(reply, {'local': False})
            dispatch.assert_not_called()
            self.assertFalse((manager.root / row['pod_id'] / 'placement.json').exists())

            controller._get.return_value = {'spec': {'volumeName': 'local-volume'}}
            reply = manager.request(row['task_id'], '/v2/layer/checkpoint', request, dispatch)
            self.assertEqual(reply, {'local': True})
            dispatch.assert_called_once()

    def test_never_bound_layer_can_be_consumed_after_capacity_returns(self):
        from control import scratch_resource_name
        from execution_pod import ExecutionPodController
        from layer_checkpoint import checkpoint
        from runner_journal import save
        from unittest.mock import Mock

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        key = allocation_key(b)
        folder = manager.root / b['pod_id']
        journal = folder / key
        journal.mkdir(parents=True)
        save(folder / 'placement.json', b)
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
        request = dict(placement=b, stint_id=str(uuid4()), lease_expires_at=int(time.time()) + 25)

        def capture(**extra):
            return manager.request(b['task_id'], '/v2/layer/checkpoint', dict(request, **extra), checkpoint)

        from execution_pod import ExecutionPodError
        with patch.object(controller, '_get', return_value=None):
            with self.assertRaises(ExecutionPodError) as missing:
                capture()
            self.assertEqual(missing.exception.code, 'layer_gone')
            with self.assertRaisesRegex(ValueError, 'volume unavailable'):
                capture(snapshot=True)

        with self.assertRaisesRegex(ValueError, 'volume unavailable'):
            capture(snapshot=True)
        claim['status']['phase'] = 'Lost'
        with self.assertRaisesRegex(ValueError, 'volume unavailable'):
            capture()
        claim['status']['phase'] = 'Pending'
        controller.touch_space(key)
        state = journal / 'execution-v2-spaces' / (scratch_resource_name(key) + '.json')
        original = json.loads(state.read_bytes())
        save(state, dict(original, volume={'uid': 'earlier-volume'}))
        with self.assertRaisesRegex(ValueError, 'volume unavailable'):
            capture()
        save(state, original)
        self.assertEqual(capture(), {'local': False})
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

    def test_fold_during_deferred_purge_preserves_waiting_snapshot(self):
        import itertools
        import tarfile
        from unittest.mock import Mock
        from uuid import UUID, uuid5
        from control import Handler, scratch_resource_name
        from execution_pod import ExecutionPodController, ExecutionPodError
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        row = binding()
        key = allocation_key(row)
        journal = manager.root / row['pod_id'] / key
        journal.mkdir(parents=True)
        save(journal.parent / 'placement.json', row)
        backend = Mock(root=journal, binding=row, command=[], environment=None)
        controller = ExecutionPodController(backend, dict(claim_name='task-layer-' + row['layer_id']))
        manager.controller = lambda _: controller
        claim = dict(metadata=dict(uid='claim'), spec=dict(volumeName='volume'))
        volume = dict(metadata=dict(uid='original', finalizers=['kubernetes.io/pv-controller']),
                      spec=dict(claimRef=dict(uid='claim'), persistentVolumeReclaimPolicy='Delete'))
        resources = {'pvc': claim, 'pv': volume}
        controller._get = lambda kind, _: resources.get(kind)
        controller._stop = Mock()
        controller._terminate_recorded_pod = Mock()
        backend.kube.side_effect = lambda args: resources.pop(args[1], None)

        def request(route, **fields):
            body = dict(placement=row, lease_expires_at=int(time.time()) + 25, **fields)
            return manager.request(row['task_id'], '/v2/' + route, body, Handler.dispatch_pod)

        def capture(stint):
            return request('layer/checkpoint', stint_id=stint, snapshot=True)

        # Same name as the release owner in wait_release.rs. Only the Kubernetes
        # reader is simulated. Capture, deletion, journaling and reads use the Runner.
        original = str(uuid5(UUID(row['layer_id']), f"waiting-release:{row['pod_id']}:1:1"))
        payload = b'edited by reviewer'
        source = self.root / 'upper.tar'
        with tarfile.open(source, 'w') as tar:
            member = tarfile.TarInfo('work/review.md')
            member.size = len(payload)
            tar.addfile(member, io.BytesIO(payload))
        with patch('layer_checkpoint.archive_command', return_value=nullcontext((['cat', str(source)], None))):
            expected = capture(original)
        with patch('time.monotonic', itertools.count(0, 121).__next__), self.assertRaises(ExecutionPodError) as error:
            request('pods/delete')
        self.assertEqual(error.exception.code, 'purge_unconfirmed')
        self.assertNotIn('pvc', resources)
        state = journal / 'execution-v2-spaces' / (scratch_resource_name(key) + '.json')
        pending = state.read_bytes()

        fold = str(uuid4())
        self.assertEqual(capture(fold), expected)
        self.assertEqual(capture(fold), expected)
        page = request('layer/manifest', stint_id=fold, offset=0)
        entry, = page['entries']
        self.assertEqual(entry['path'], 'work/review.md')
        content = request('layer/read', stint_id=fold, offset=entry['offset'], limit=entry['size'])
        self.assertEqual(base64.b64decode(content['data']), payload)
        request('layer/release', stint_id=fold)
        self.assertEqual(state.read_bytes(), pending)
        self.assertEqual(capture(original), expected)
        self.assertEqual(request('layer/manifest', stint_id=original, offset=0), page)
        resources.clear()
        self.assertTrue(request('pods/delete')['deleted'])
        # A confirmed purge reclaims the owner archive even if the server never
        # comes back to release it (the Task woke or ended first).
        self.assertFalse(list((journal.parent / 'checkpoints').glob('*')))
        request('layer/release', stint_id=original)
        self.assertFalse(list((journal.parent / 'checkpoints').glob('*.tar')))

    def test_newer_generation_reclaims_retained_waiting_snapshot(self):
        from layer_checkpoint import waiting_release_archive
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        row = binding()
        folder = manager.root / row['pod_id']
        (folder / allocation_key(row)).mkdir(parents=True)
        (folder / allocation_key(row) / 'stopped.json').write_text('{}')
        save(folder / 'placement.json', row)
        owned = waiting_release_archive(folder, row)
        owned.parent.mkdir()
        owned.write_bytes(b'tree')
        save(owned.with_suffix('.json'), dict(local=True))
        other = owned.parent / (str(uuid4()) + '.tar')
        other.write_bytes(b'fold')
        manager.controller = lambda _: SimpleNamespace(backend=SimpleNamespace(root=folder))

        def quiesce(placement):
            body = dict(placement=placement, lease_expires_at=int(time.time()) + 25)
            return manager.request(row['task_id'], '/v2/layer/quiesce', body, lambda *_: {'quiescent': True})

        quiesce(row)
        self.assertTrue(owned.exists())
        # The Task woke on this placement; when that incarnation ends, the next
        # generation adopts the Pod and captures its own tree.
        quiesce(dict(row, pod_generation=2, task_generation=2))
        self.assertFalse(owned.exists())
        self.assertFalse(owned.with_suffix('.json').exists())
        self.assertTrue(other.exists())

    def test_waiting_snapshot_requires_exact_generation_and_pending_purge(self):
        from uuid import UUID, uuid5
        from control import scratch_resource_name
        from layer_checkpoint import checkpoint
        from runner_journal import save

        row = dict(binding(), pod_generation=2, task_generation=3)
        key = allocation_key(row)
        backend = SimpleNamespace(binding=row, root=self.root / key)
        state = backend.root / 'execution-v2-spaces' / (scratch_resource_name(key) + '.json')
        state.parent.mkdir(parents=True)
        pending = dict(scratch_space_id=key, purging=True, purged=False, volume=dict(uid='pv', name='layer'))
        save(state, pending)
        controller = SimpleNamespace(backend=backend, config={'claim_name': 'layer'}, _get=lambda *_: None)
        archives = self.root / 'checkpoints'
        archives.mkdir()
        owner = str(uuid5(UUID(row['layer_id']), f"waiting-release:{row['pod_id']}:2:3"))
        payload = b'original'
        data = archives / (owner + '.tar')
        data.write_bytes(payload)
        save(archives / (owner + '.json'), dict(local=True, bytes=len(payload), digest=sha(payload)))
        target = str(uuid4())
        request = dict(stint_id=target, scratch_space_id=key, snapshot=True)

        def capture():
            return checkpoint(controller, '/v2/layer/checkpoint', request)

        for changes in (dict(pod_generation=3), dict(task_generation=4), dict(layer_id=str(uuid4())),
                        dict(pod_id=str(uuid4()))):
            backend.binding = dict(row, **changes)
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, 'volume unavailable'):
                capture()
        backend.binding = row
        for changes in (dict(purging=False), dict(purged=True), dict(volume=None), dict(scratch_space_id='other')):
            save(state, dict(pending, **changes))
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, 'volume unavailable'):
                capture()
        save(state, pending)
        for bad in (b'truncated', b'modified'):
            data.write_bytes(bad)
            with self.assertRaisesRegex(ValueError, 'integrity'):
                capture()
        handle = archives / (target + '.tar')
        self.assertFalse(handle.exists())
        data.write_bytes(payload)
        # A receipt with archive identity must name the owner. The Fold
        # receipt must name its own Stint without changing the owner's.
        receipt = archives / (owner + '.json')
        original = json.loads(receipt.read_bytes())
        identified = dict(original, layer_id=row['layer_id'], stint_id=owner)
        for bad in ({'layer_id': str(uuid4())}, {'stint_id': str(uuid4())}):
            save(receipt, dict(identified, **bad))
            with self.subTest(identity=bad), self.assertRaisesRegex(ValueError, 'identity'):
                capture()
            self.assertFalse(handle.exists())
        save(receipt, identified)
        handle.hardlink_to(data)  # Simulate a crash before the new receipt was published.
        self.assertEqual(capture(), original)
        self.assertEqual(capture(), original)
        self.assertEqual(json.loads(receipt.read_bytes()), identified)
        self.assertEqual(json.loads((archives / (target + '.json')).read_bytes()),
                         dict(identified, stint_id=target))
        checkpoint(controller, '/v2/layer/release', dict(request, stint_id=owner))
        self.assertEqual(handle.read_bytes(), payload)

    def test_stopped_layer_checkpoint_uses_a_fenced_read_only_reader(self):
        from layer_checkpoint import archive_command

        row = binding()
        calls = []
        deadline = int(time.time()) + 25
        backend = SimpleNamespace(
            binding=row,
            runner=SimpleNamespace(
                task_pods=SimpleNamespace(
                    deadlines={(row['pod_id'], row['pod_generation']): deadline}
                )
            ),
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
        controller = SimpleNamespace(
            backend=backend,
            config={
                'claim_name': 'task-layer-' + row['layer_id'],
                'helper_image': 'trusted',
                'runtime_class': 'runsc',
            },
            _get=lambda kind, name: (
                {'spec': {'volumeName': 'local-volume'}}
                if kind == 'pvc'
                else old if name == reader_name else None
            ),
        )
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
            self.assertEqual(int(command[-1]), deadline)
        self.assertEqual(calls[-1][0][:3], ['delete', 'pod', 'layer-read-' + stint])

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


def test_layer_manifest_pages_preserve_snapshot_ranges_and_whiteouts(tmp_path):
    import io
    import tarfile
    from layer_checkpoint import manifest_page

    data = tmp_path / 'checkpoint.tar'
    with tarfile.open(data, 'w', format=tarfile.PAX_FORMAT) as archive:
        for i in range(513):
            path = 'work/threads/t/' + 'a' * 100 + str(i)
            header = tarfile.TarInfo(path)
            header.size = 2
            archive.addfile(header, io.BytesIO(i.to_bytes(2, 'big')))
        header = tarfile.TarInfo('work/shared/removed')
        header.type = tarfile.CHRTYPE
        archive.addfile(header)
    page = manifest_page(data, 0)
    last = manifest_page(data, page['next'])
    assert len(page['entries']) == 512
    assert last['next'] is None
    assert last['entries'][1]['path'] == 'work/shared/removed'
    assert last['entries'][1]['kind'] == 'deleted'
    with data.open('rb') as source:
        for i, entry in enumerate(page['entries'] + last['entries'][:1]):
            source.seek(entry['offset'])
            assert int.from_bytes(source.read(entry['size']), 'big') == i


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

    def test_inspect_only_never_captures_deletes_stages_mutates_placement_or_short_circuits(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        stint = str(uuid4())
        calls = []
        controller = self._controller(manager, b)
        controller.backend.kube.side_effect = lambda *a, **kw: calls.append(('kube', a))
        controller.stop = lambda *a, **kw: calls.append(('stop', a))
        manager.controller = lambda _: controller

        req = dict(placement=b, stint_id=stint, inspect_only=True, lease_expires_at=int(time.time()) + 25)
        res = manager.request(b['task_id'], '/v2/layer/checkpoint', req, checkpoint)
        self.assertEqual(res, {'claim': 'missing', 'data': None, 'marker': None, 'verified': False})
        self.assertFalse((manager.root / b['pod_id'] / 'placement.json').exists())
        self.assertFalse((manager.root / b['pod_id'] / 'checkpoints').exists())
        self.assertEqual(calls, [])

        # Existing placement at gen 1: inspect_only at gen 2 must not mutate placement or stop gen 1.
        save(manager.root / b['pod_id'] / 'placement.json', b)
        gen2 = dict(b, pod_generation=2, task_generation=2)
        req2 = dict(placement=gen2, stint_id=stint, inspect_only=True, lease_expires_at=int(time.time()) + 25)
        with patch('layer_checkpoint.archive_command') as archive_cmd:
            res2 = manager.request(b['task_id'], '/v2/layer/checkpoint', req2, checkpoint)
        archive_cmd.assert_not_called()
        self.assertEqual(res2, {'claim': 'missing', 'data': None, 'marker': None, 'verified': False})
        self.assertEqual(json.loads((manager.root / b['pod_id'] / 'placement.json').read_bytes()), b)
        self.assertEqual(calls, [])

        # Generation fence, wrong layer, retired, and conflicting snapshot are rejected.
        stale = dict(req, placement=b)
        save(manager.root / b['pod_id'] / 'placement.json', gen2)
        with self.assertRaises(ExecutionPodError) as err:
            manager.request(b['task_id'], '/v2/layer/checkpoint', stale, checkpoint)
        self.assertEqual(err.exception.code, 'stale_generation')
        with self.assertRaises(ValueError):
            manager.request(b['task_id'], '/v2/layer/checkpoint', dict(req2, snapshot=True), checkpoint)

    def test_inspect_only_archive_states_including_corrupt_orphan_and_proven_identity(self):
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        controller = self._controller(manager, b)
        manager.controller = lambda _: controller
        save(manager.root / b['pod_id'] / 'placement.json', b)
        checkpoints = manager.root / b['pod_id'] / 'checkpoints'
        checkpoints.mkdir(parents=True)

        # 1. Valid complete pair written by normal checkpoint with versions
        stint_ok = str(uuid4())
        tar_bytes = b'valid-tar-payload'
        pvc = self._pvc(b)
        pv = self._pv()
        valid_ctrl = self._controller(manager, b, pvc=pvc, pv=pv)
        manager.controller = lambda _: valid_ctrl
        versions = {'base': str(uuid4()), 'inherited': str(uuid4())}

        def fake_run(cmd, env=None, input=b'', stdout=None, **kw):
            stdout.write(tar_bytes)
            return SimpleNamespace(returncode=0)

        with patch('layer_checkpoint.archive_command', return_value=nullcontext((['echo'], b''))), \
             patch('layer_checkpoint.subprocess.run', side_effect=fake_run):
            saved = manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint_ok, versions=versions, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(saved, {'local': True, 'digest': sha(tar_bytes), 'bytes': len(tar_bytes), 'versions': versions})
        marker_raw = (checkpoints / (stint_ok + '.json')).read_bytes()
        inspected = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_ok, inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(inspected, {
            'claim': 'original',
            'data': {'digest': sha(tar_bytes), 'bytes': len(tar_bytes)},
            'marker': {'digest': sha(marker_raw), 'bytes': len(marker_raw)},
            'verified': True,
            'versions': versions,
        })

        # Legacy/no-versions verified checkpoint omits versions and never infers them from request.
        stint_no_ver = str(uuid4())
        with patch('layer_checkpoint.archive_command', return_value=nullcontext((['echo'], b''))), \
             patch('layer_checkpoint.subprocess.run', side_effect=fake_run):
            saved_no_ver = manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint_no_ver, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertNotIn('versions', saved_no_ver)
        cached_no_ver = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_no_ver, versions=versions, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertNotIn('versions', cached_no_ver)
        inspected_no_ver = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_no_ver, inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertTrue(inspected_no_ver['verified'])
        self.assertNotIn('versions', inspected_no_ver)

        # 2. Orphan tar
        stint_tar = str(uuid4())
        (checkpoints / (stint_tar + '.tar')).write_bytes(b'orphan-tar')
        res_tar = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_tar, inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(res_tar, {
            'claim': 'original',
            'data': {'digest': sha(b'orphan-tar'), 'bytes': 10},
            'marker': None,
            'verified': False,
        })

        # 3. Raw .json only
        stint_json = str(uuid4())
        raw_json = b'{"local":true}'
        (checkpoints / (stint_json + '.json')).write_bytes(raw_json)
        res_json = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_json, inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(res_json, {
            'claim': 'original',
            'data': None,
            'marker': {'digest': sha(raw_json), 'bytes': len(raw_json)},
            'verified': False,
        })

        # 4. Corrupt non-UTF8 marker + tar
        stint_corrupt = str(uuid4())
        corrupt_raw = b'{corrupt\xff\xfe'
        (checkpoints / (stint_corrupt + '.tar')).write_bytes(b'tar-data')
        (checkpoints / (stint_corrupt + '.json')).write_bytes(corrupt_raw)
        res_corrupt = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=stint_corrupt, inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(res_corrupt, {
            'claim': 'original',
            'data': {'digest': sha(b'tar-data'), 'bytes': 8},
            'marker': {'digest': sha(corrupt_raw), 'bytes': len(corrupt_raw)},
            'verified': False,
        })

        # 5. Valid JSON marker missing proven layer_id/stint_id or mismatched digest/layer/stint
        for bad_meta in (
            {'local': True, 'digest': sha(b'tar-data'), 'bytes': 8},
            {'local': True, 'digest': sha(b'tar-data'), 'bytes': 8, 'layer_id': str(uuid4()), 'stint_id': stint_corrupt},
            {'local': True, 'digest': sha(b'tar-data'), 'bytes': 8, 'layer_id': b['layer_id'], 'stint_id': str(uuid4())},
            {'local': True, 'digest': sha(b'other'), 'bytes': 8, 'layer_id': b['layer_id'], 'stint_id': stint_corrupt},
            {'local': True, 'digest': sha(b'tar-data'), 'bytes': 9, 'layer_id': b['layer_id'], 'stint_id': stint_corrupt},
            {'local': False, 'digest': sha(b'tar-data'), 'bytes': 8, 'layer_id': b['layer_id'], 'stint_id': stint_corrupt},
        ):
            raw = json.dumps(bad_meta).encode()
            (checkpoints / (stint_corrupt + '.json')).write_bytes(raw)
            res = manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint_corrupt, inspect_only=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
            self.assertFalse(res['verified'], bad_meta)

    def test_inspect_only_claim_states_and_probe_fail_closed(self):
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        stint = str(uuid4())
        (manager.root / b['pod_id']).mkdir(parents=True)
        save(manager.root / b['pod_id'] / 'placement.json', b)

        def inspect(pvc, pv=None):
            controller = self._controller(manager, b, pvc=pvc, pv=pv)
            manager.controller = lambda _: controller
            return manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint, inspect_only=True, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )['claim']

        # Before any claim recorded: Pending unbound -> 'unbound'; a pre-upgrade claim is never proof of the original volume
        self.assertEqual(inspect(self._pvc(b, volume_name=None, phase='Pending')), 'unbound')
        self.assertEqual(inspect(self._pvc(b), self._pv()), 'legacy')

        # Normal use records verified claim identity via _admit_pod / ensure / checkpoint
        pvc = self._pvc(b)
        pv = self._pv()
        ctrl = self._controller(manager, b, pvc=pvc, pv=pv)
        manager.controller = lambda _: ctrl
        with patch('layer_checkpoint.archive_command', return_value=nullcontext((['echo'], b''))), \
             patch('layer_checkpoint.subprocess.run', side_effect=lambda *a, stdout=None, **kw: (stdout.write(b'ok'), SimpleNamespace(returncode=0))[1]):
            manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        self.assertEqual(inspect(pvc, pv), 'original')
        self.assertEqual(inspect(None), 'missing')
        # Same name but different PVC UID, replacement Pending PVC, wrong PV UID, missing PV, Lost, or wrong claimRef -> unidentified
        self.assertEqual(inspect(self._pvc(b, uid='pvc-uid-2'), self._pv(claim_uid='pvc-uid-2')), 'unidentified')
        self.assertEqual(inspect(self._pvc(b, uid='pvc-uid-2', volume_name=None, phase='Pending')), 'unidentified')
        self.assertEqual(inspect(pvc, self._pv(uid='pv-uid-2')), 'unidentified')
        self.assertEqual(inspect(pvc, None), 'unidentified')
        self.assertEqual(inspect(self._pvc(b, phase='Lost'), pv), 'unidentified')
        self.assertEqual(inspect(pvc, self._pv(claim_uid='other-pvc')), 'unidentified')

        # Fail closed on probe errors
        def boom(*_):
            raise RuntimeError('apiserver unreachable')

        with self.assertRaises(RuntimeError):
            inspect(boom)
        with self.assertRaises(RuntimeError):
            inspect(pvc, boom)

    def test_layer_read_streams_raw_marker_chunks_and_keeps_ordinary_reads(self):
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        stint = str(uuid4())
        (manager.root / b['pod_id']).mkdir(parents=True)
        save(manager.root / b['pod_id'] / 'placement.json', b)
        controller = self._controller(manager, b)
        manager.controller = lambda _: controller
        checkpoints = manager.root / b['pod_id'] / 'checkpoints'
        checkpoints.mkdir(parents=True)
        (checkpoints / (stint + '.tar')).write_bytes(b'abcdef')
        raw_marker = b'{"corrupt":\xffraw-bytes'
        (checkpoints / (stint + '.json')).write_bytes(raw_marker)

        chunk = manager.request(
            b['task_id'], '/v2/layer/read',
            dict(placement=b, stint_id=stint, offset=2, limit=3, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(base64.b64decode(chunk['data']), b'cde')

        m1 = manager.request(
            b['task_id'], '/v2/layer/read',
            dict(placement=b, stint_id=stint, offset=0, limit=10, marker=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        m2 = manager.request(
            b['task_id'], '/v2/layer/read',
            dict(placement=b, stint_id=stint, offset=10, limit=20, marker=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(base64.b64decode(m1['data']) + base64.b64decode(m2['data']), raw_marker)
        with self.assertRaises(ValueError):
            manager.request(
                b['task_id'], '/v2/layer/read',
                dict(placement=b, stint_id=stint, offset=0, limit=10, marker='yes', lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )

        # Once the copies are preserved, the Runner releases both files even
        # though the claim is gone (#1577).
        missing = self._controller(manager, b, pvc=None)
        manager.controller = lambda _: missing
        released = manager.request(
            b['task_id'], '/v2/layer/release',
            dict(placement=b, stint_id=stint, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(released, {'released': True})
        self.assertFalse((checkpoints / (stint + '.tar')).exists())
        self.assertFalse((checkpoints / (stint + '.json')).exists())

    def test_prune_confirm_missing_rechecks_fences_and_refuses_present_pvc(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        calls = []

        # Missing PVC, only unrelated Pods on other claims, no placement marker yet -> typed layer_gone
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
        save(manager.root / b['pod_id'] / 'placement.json', b)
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

    def test_normal_prune_fences_missing_marker_and_wrong_identity(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        pvc = self._pvc(b)
        pv = self._pv()
        calls = []
        ctrl = self._controller(manager, b, pvc=pvc, pv=pv)
        ctrl.backend.kube.side_effect = lambda *a, **kw: calls.append(a)
        manager.controller = lambda _: ctrl

        # No placement marker and no claim marker -> must refuse and never mount/create pod
        with self.assertRaises(ExecutionPodError):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, digest=sha(b'{}'), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(calls, [])

        # Placement marker present with pre-existing normal claim (no claim.json) still works and records claim.json
        save(manager.root / b['pod_id'] / 'placement.json', b)
        staging = manager.staging(b)
        staging.mkdir(parents=True, exist_ok=True)
        receipt = b'{}'
        (staging / sha(receipt)).write_bytes(receipt)
        with patch('layer_checkpoint.archive_command', wraps=__import__('layer_checkpoint').archive_command), \
             patch('layer_checkpoint.subprocess.run', return_value=SimpleNamespace(returncode=0, stdout=b'{"bytes":0}')):
            ctrl.backend.kube.return_value = SimpleNamespace(returncode=0, stdout=b'')
            ctrl.backend.kube.side_effect = None
            res = manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, digest=sha(receipt), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(res, {'bytes': 0})
        self.assertTrue((manager.root / b['pod_id'] / 'claim.json').exists())

        # Swapped PVC UID -> refused
        ctrl_wrong = self._controller(manager, b, pvc=self._pvc(b, uid='wrong-uid'), pv=self._pv(claim_uid='wrong-uid'))
        ctrl_wrong.backend.kube.side_effect = lambda *a, **kw: calls.append(a)
        manager.controller = lambda _: ctrl_wrong
        with self.assertRaises(ExecutionPodError):
            manager.request(
                b['task_id'], '/v2/layer/prune',
                dict(placement=b, digest=sha(receipt), lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(calls, [])

    def test_corrupt_or_partial_archive_preserved_when_no_claim_and_never_bound_safe(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint, never_bound
        from runner_journal import save

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        stint = str(uuid4())
        checkpoints = manager.root / b['pod_id'] / 'checkpoints'
        checkpoints.mkdir(parents=True)
        (checkpoints / (stint + '.tar')).write_bytes(b'partial-tar')
        (checkpoints / (stint + '.json')).write_bytes(b'{corrupt')

        ctrl = self._controller(manager, b, pvc=None)
        manager.controller = lambda _: ctrl
        # Even with previous is None, existing corrupt/partial archive must not short-circuit local:false or be wiped.
        with self.assertRaises(ExecutionPodError) as missing:
            manager.request(
                b['task_id'], '/v2/layer/checkpoint',
                dict(placement=b, stint_id=stint, lease_expires_at=int(time.time()) + 25),
                checkpoint,
            )
        self.assertEqual(missing.exception.code, 'layer_gone')
        self.assertEqual((checkpoints / (stint + '.tar')).read_bytes(), b'partial-tar')
        self.assertEqual((checkpoints / (stint + '.json')).read_bytes(), b'{corrupt')

        # Once a bound claim was recorded, a replacement Pending PVC is NOT never_bound.
        pending = self._pvc(b, uid='new-pending', volume_name=None, phase='Pending')
        self.assertTrue(never_bound(ctrl.backend, pending))
        save(manager.root / b['pod_id'] / 'claim.json', {
            'layer_id': b['layer_id'], 'scratch_space_id': b['scratch_space_id'],
            'claim_name': 'task-layer-' + b['layer_id'], 'claim_uid': 'old-uid',
            'volume_name': 'pv-1', 'volume_uid': 'pv-uid-1',
        })
        self.assertFalse(never_bound(ctrl.backend, pending))

    def test_http_routes_inspect_only_read_marker_and_confirm_missing(self):
        import http.client
        import threading
        from http.server import ThreadingHTTPServer
        from handler_fixture import Handler

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        stint = str(uuid4())
        ctrl = self._controller(manager, b, pvc=None)
        manager.controller = lambda _: ctrl
        checkpoints = manager.root / b['pod_id'] / 'checkpoints'
        checkpoints.mkdir(parents=True)
        (checkpoints / (stint + '.json')).write_bytes(b'raw-marker')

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
            payload = json.loads(resp.read())
            status = resp.status
            conn.close()
            return status, payload

        try:
            st, inspected = post('layer/checkpoint', {'stint_id': stint, 'inspect_only': True})
            self.assertEqual(st, 200)
            self.assertEqual(inspected, {
                'claim': 'missing', 'data': None,
                'marker': {'digest': sha(b'raw-marker'), 'bytes': 10},
                'verified': False,
            })
            st, read = post('layer/read', {'stint_id': stint, 'offset': 0, 'limit': 64, 'marker': True})
            self.assertEqual(st, 200)
            self.assertEqual(base64.b64decode(read['data']), b'raw-marker')
            st, gone = post('layer/prune', {'confirm_missing': True})
            self.assertEqual(st, 409)
            self.assertEqual(gone['code'], 'layer_gone')
        finally:
            server.shutdown()
            server.server_close()
            thread.join()

    def test_normal_ensure_records_claim_identity_and_normal_prune_accepts_original(self):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import checkpoint

        manager = TaskPods(SimpleNamespace(root=self.root))
        b = binding()
        pvc = self._pvc(b)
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
                dict(settings, lease_expires_at=int(time.time()) + 25),
                lambda c, _p, s: c.ensure(s),
            )
        self.assertTrue(res['ready'])
        recorded = json.loads((manager.root / b['pod_id'] / 'claim.json').read_bytes())
        self.assertEqual(recorded['claim_uid'], 'pvc-uid-1')
        self.assertEqual(recorded['volume_name'], 'pv-1')
        self.assertEqual(recorded['volume_uid'], 'pv-uid-1')

        # Now Pod stops; inspect_only sees original, and normal prune accepts original PVC.
        ctrl_stopped = self._controller(manager, b, pvc=pvc, pv=pv, pod=None)
        manager.controller = lambda _: ctrl_stopped
        inspected = manager.request(
            b['task_id'], '/v2/layer/checkpoint',
            dict(placement=b, stint_id=str(uuid4()), inspect_only=True, lease_expires_at=int(time.time()) + 25),
            checkpoint,
        )
        self.assertEqual(inspected['claim'], 'original')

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

        # Swapped PVC on ensure is refused before patching or running a Pod.
        ctrl_wrong = self._controller(manager, b, pvc=self._pvc(b, uid='pvc-uid-2'), pv=self._pv(claim_uid='pvc-uid-2'), pod=None)
        manager.controller = lambda _: ctrl_wrong
        with self.assertRaises(ExecutionPodError) as err:
            manager.request(
                b['task_id'], '/v2/pods/ensure',
                dict(settings, lease_expires_at=int(time.time()) + 25),
                lambda c, _p, s: c.ensure(s),
            )
        self.assertEqual(err.exception.code, 'unconfirmed_layer_volume')


class PriorPodArchiveTests(TestCase):
    """A replaced Pod's archives and a handed-over Task's placement (#1710)."""

    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.manager = TaskPods(SimpleNamespace(root=Path(self.folder.name)))
        self.current = binding()
        self.current.update(pod_generation=5, task_generation=5)

    def ask(self, **fields):
        body = dict(placement=self.current, lease_expires_at=int(time.time()) + 25, **fields)
        return self.manager.request(self.current['task_id'], '/v2/layer/prior', body, None)

    def prior_folder(self, generation=3, **changes):
        from runner_journal import save

        prior = dict(self.current, pod_id=str(uuid4()), pod_generation=generation, **changes)
        folder = self.manager.root / prior['pod_id']
        (folder / 'checkpoints').mkdir(parents=True)
        save(folder / 'placement.json', prior)
        return prior, folder

    def archive(self, folder, stint, data=b'archive', layer=None):
        (folder / 'checkpoints' / (stint + '.tar')).write_bytes(data)
        (folder / 'checkpoints' / (stint + '.json')).write_text(json.dumps({
            'local': True, 'digest': sha(data), 'bytes': len(data),
            'layer_id': layer or self.current['layer_id'], 'stint_id': stint,
        }))

    def test_a_retired_prior_pod_still_shows_and_serves_its_verified_archive(self):
        prior, folder = self.prior_folder()
        (folder / 'retired.json').write_text('3')
        stint = str(uuid4())
        self.archive(folder, stint)
        reply = self.ask(action='inspect', pod_id=prior['pod_id'], pod_generation=3, stint_id=stint)
        self.assertEqual(reply['pod'], 'present')
        self.assertTrue(reply['verified'])
        self.assertEqual(reply['data'], {'digest': sha(b'archive'), 'bytes': 7})
        chunk = self.ask(action='read', pod_id=prior['pod_id'], pod_generation=3, stint_id=stint,
                         offset=0, marker=False)
        self.assertEqual(base64.b64decode(chunk['data']), b'archive')
        # Reading never adopts the current placement or touches the prior marker.
        self.assertFalse((self.manager.root / self.current['pod_id'] / 'placement.json').exists())
        self.assertEqual(json.loads((folder / 'placement.json').read_bytes()), prior)

    def test_a_gone_folder_or_missing_files_confirm_absence(self):
        gone = self.ask(action='inspect', pod_id=str(uuid4()), pod_generation=3, stint_id=str(uuid4()))
        self.assertEqual(gone, {'pod': 'absent', 'data': None, 'marker': None, 'verified': False})
        prior, _ = self.prior_folder()
        empty = self.ask(action='inspect', pod_id=prior['pod_id'], pod_generation=3, stint_id=str(uuid4()))
        self.assertEqual(empty, {'pod': 'present', 'data': None, 'marker': None, 'verified': False})

    def test_a_prior_marker_of_another_layer_or_an_older_generation_is_refused(self):
        from execution_pod import ExecutionPodError

        other, _ = self.prior_folder(layer_id=str(uuid4()))
        older, _ = self.prior_folder(generation=2)
        for prior, generation in ((other, 3), (older, 3)):
            with self.assertRaises(ExecutionPodError) as refusal:
                self.ask(action='inspect', pod_id=prior['pod_id'], pod_generation=generation,
                         stint_id=str(uuid4()))
            self.assertEqual(refusal.exception.code, 'stale_generation')
            self.assertEqual(refusal.exception.detail['reason'], 'prior_pod_mismatch')
        with self.assertRaises(ValueError):
            self.ask(action='inspect', pod_id=self.current['pod_id'], pod_generation=3, stint_id=str(uuid4()))

    def test_another_layers_archive_in_the_prior_folder_is_not_verified(self):
        prior, folder = self.prior_folder()
        stint = str(uuid4())
        self.archive(folder, stint, layer=str(uuid4()))
        reply = self.ask(action='inspect', pod_id=prior['pod_id'], pod_generation=3, stint_id=stint)
        self.assertFalse(reply['verified'])
        self.assertIsNotNone(reply['data'])

    def test_a_server_confirmed_handed_over_task_may_search_prior_pods(self):
        from execution_pod import ExecutionPodError
        from runner_journal import save

        marker = self.manager.root / self.current['pod_id'] / 'placement.json'
        marker.parent.mkdir(parents=True)
        previous = dict(self.current, task_id=str(uuid4()), pod_generation=2, task_generation=2)
        save(marker, previous)
        deadline = int(time.time()) + 25
        owner = dict(
            fence={k: self.current[k] for k in ('pod_id', 'pod_generation', 'task_id', 'task_generation')},
            layer_id=self.current['layer_id'], scratch_space_id=self.current['scratch_space_id'],
            expires_at=deadline,
        )
        stint = str(uuid4())

        def ask(**changes):
            body = dict(placement=self.current, lease_expires_at=deadline, action='inspect',
                        pod_id=str(uuid4()), pod_generation=1, stint_id=stint, **changes)
            return self.manager.request(self.current['task_id'], '/v2/layer/prior', body, None)

        # Without the server's ownership assertion a changed Task is refused (#1639).
        for changes in ({}, dict(confirmed_layer_owner=dict(owner, layer_id=str(uuid4())))):
            with self.subTest(changes=changes), self.assertRaises(ExecutionPodError) as refusal:
                ask(**changes)
            self.assertEqual(refusal.exception.detail['reason'], 'placement_not_successor')
        self.assertEqual(ask(confirmed_layer_owner=owner)['pod'], 'absent')
        # Searching never adopts the placement.
        self.assertEqual(json.loads(marker.read_bytes()), previous)
