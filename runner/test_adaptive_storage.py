"""Adaptive Task Layer storage sampling, /v2/storage-capacity, and /v3/task-pods/expand tests."""

import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import time
import unittest
from unittest.mock import patch
from uuid import uuid4

from control import scratch_resource_name
from execution_pod import ExecutionPodController, ExecutionPodError
from handler_fixture import Handler
import node_guard
from runner_journal import save
from task_pod_watch import layer_labels
from task_pods import TaskPods, allocation_key, pv_pool_id


GiB = 1 << 30
MiB = 1 << 20
NOW = 1_800_000_000.0


def make_binding(pod_id=None, generation=1, layer_id=None, storage_bytes=2 * GiB):
    return {
        'pod_id': pod_id or str(uuid4()),
        'pod_generation': generation,
        'task_id': str(uuid4()),
        'task_generation': generation,
        'layer_id': layer_id or str(uuid4()),
        'scratch_space_id': str(uuid4()),
        'base_manifest': 'a' * 64,
        'manifest_bytes': 2,
        'capacity': {
            'cpu_millis': 1000,
            'memory_bytes': 2 * GiB,
            'storage_bytes': storage_bytes,
        },
    }


def make_pod(binding, *, pod_uid=None, node_name='node-a', phase='Running',
             container_id=None, epoch='1', deletion_timestamp=None):
    key = allocation_key(binding)
    name = scratch_resource_name(key)
    meta = {
        'name': name,
        'uid': pod_uid or str(uuid4()),
        'labels': layer_labels(binding),
        'annotations': {
            'aidash.run/task-placement': json.dumps(binding, sort_keys=True),
            'aidash.run/epoch': str(epoch),
        },
    }
    if deletion_timestamp:
        meta['deletionTimestamp'] = deletion_timestamp
    return {
        'metadata': meta,
        'spec': {
            'nodeName': node_name,
            'volumes': [
                {'name': 'scratch', 'persistentVolumeClaim': {'claimName': 'task-layer-' + binding['layer_id']}},
            ],
            'containers': [{'name': 'execution', 'image': 'helper@sha256:' + 'b' * 64}],
            'initContainers': [{'name': 'helpers', 'image': 'helper@sha256:' + 'b' * 64}],
        },
        'status': {
            'phase': phase,
            'conditions': [{'type': 'Ready', 'status': 'True'}],
            'containerStatuses': [{
                'name': 'execution',
                'containerID': 'containerd://' + (container_id or 'c' * 64),
                'ready': True,
                'state': {'running': {}},
                'restartCount': 0,
            }],
        },
    }


def make_claim(binding, *, claim_uid=None, volume_name='pv-a', requested_bytes=2 * GiB,
               provisioned_bytes=2 * GiB, phase='Bound', storage_class='topolvm',
               deletion_timestamp=None):
    meta = {
        'name': 'task-layer-' + binding['layer_id'],
        'uid': claim_uid or str(uuid4()),
        'labels': {
            'aidash.run/task-layer': binding['layer_id'],
            'aidash.run/scratch-space': binding['scratch_space_id'],
        },
    }
    if deletion_timestamp:
        meta['deletionTimestamp'] = deletion_timestamp
    return {
        'metadata': meta,
        'spec': {
            'storageClassName': storage_class,
            'volumeName': volume_name,
            'resources': {'requests': {'storage': str(requested_bytes)}},
        },
        'status': {
            'phase': phase,
            'capacity': {'storage': str(provisioned_bytes)},
        },
    }


def make_pv(volume_name, claim_name, claim_uid, *, node_name='node-a',
            driver='topolvm.io', storage_class='topolvm',
            topology_key='topology.topolvm.io/node', device_class=None):
    attrs = {}
    if device_class:
        attrs['topolvm.io/device-class'] = device_class
    csi = {'driver': driver, 'volumeHandle': 'vol-' + volume_name}
    if attrs:
        csi['volumeAttributes'] = attrs
    return {
        'metadata': {'name': volume_name, 'uid': str(uuid4())},
        'spec': {
            'storageClassName': storage_class,
            'csi': csi,
            'claimRef': {'name': claim_name, 'uid': claim_uid},
            'nodeAffinity': {
                'required': {
                    'nodeSelectorTerms': [{
                        'matchExpressions': [{
                            'key': topology_key,
                            'operator': 'In',
                            'values': [node_name],
                        }],
                    }],
                },
            },
        },
    }


def merge_patch(target, patch_data):
    """Apply a JSON merge patch; metadata.uid and resourceVersion are preconditions only."""
    for key, value in patch_data.items():
        if key in ('uid', 'resourceVersion') and 'name' in target:
            continue
        if isinstance(value, dict) and isinstance(target.get(key), dict):
            merge_patch(target[key], value)
        elif isinstance(value, dict):
            target[key] = {}
            merge_patch(target[key], value)
        else:
            target[key] = value


class FakeCluster:
    """In-memory Kubernetes API state for Runner storage capacity, sampling, and expand."""

    def __init__(self, root, *, storage_class='topolvm', allow_expansion=True,
                 provisioner='topolvm.io', node_guard_enabled=True, max_capacity_bytes=0):
        self.root = Path(root)
        self.token = 'test-token'
        self.pods = {}
        self.claims = {}
        self.pvs = {}
        self.nodes = {}
        self.csi_capacities = []
        self.csi_error = None
        self.sc_error = None
        self.patch_error = None
        self.storage_class = storage_class
        self.allow_expansion = allow_expansion
        self.provisioner = provisioner
        self.kube_calls = []
        self.usage_by_pod = {}
        self.guard_error = None

        class Backend:
            def __init__(self, outer):
                self.outer = outer
                self.root = outer.root
                self.token = outer.token
                self.command = ['kubectl']
                self.environment = {}

            def prepare_helper_exec(self, arguments):
                return arguments, b''

            def kube(self, arguments, data=None, timeout=45, check=True):
                return self.outer.kube(arguments, data=data, timeout=timeout, check=check)

            def kube_json(self, arguments, data=None):
                return self.outer.kube_json(arguments, data=data)

            def guard_storage_usage(self, pod, container_name, container_id, epoch, volume_name):
                return self.outer.guard_storage_usage(
                    pod, container_name, container_id, epoch, volume_name
                )

            def __getattr__(self, name):
                return getattr(self.outer, name)

        self.runner = Backend(self)
        self.config = {
            'namespace': 'sandbox',
            'runtime_class': 'aidash-gvisor',
            'helper_image': 'helper@sha256:' + 'b' * 64,
            'resolved_image_source': 'imageVolume',
            'storage_class': storage_class,
            'node_guard_enabled': node_guard_enabled,
            'max_capacity_bytes': max_capacity_bytes,
        }
        self.execution_pods = ExecutionPodController(self.runner, self.config, admitted=True)
        self.task_pods = TaskPods(self.runner)

    def add_node(self, name, extra_labels=None):
        labels = {
            'kubernetes.io/hostname': name,
            'topology.topolvm.io/node': name,
        }
        if extra_labels:
            labels.update(extra_labels)
        self.nodes[name] = {'metadata': {'name': name, 'labels': labels}}

    def guard_storage_usage(self, pod, container_name, container_id, epoch, volume_name):
        if self.guard_error is not None:
            raise self.guard_error
        uid = pod['metadata']['uid']
        sample = dict(self.usage_by_pod[uid])
        sample.setdefault('volume_name', volume_name)
        return sample

    def kube_json(self, arguments, data=None):
        result = self.kube(arguments, data=data, check=True)
        return json.loads(result.stdout)

    def kube(self, arguments, data=None, timeout=45, check=True):
        self.kube_calls.append(list(arguments))
        verb = arguments[0]
        if verb == 'get':
            kind = arguments[1]
            if kind == 'csistoragecapacities.storage.k8s.io':
                if self.csi_error is not None:
                    if check:
                        raise RuntimeError(self.csi_error)
                    return SimpleNamespace(returncode=1, stdout=b'', stderr=self.csi_error.encode())
                return SimpleNamespace(
                    returncode=0,
                    stdout=json.dumps({'items': self.csi_capacities}).encode(),
                    stderr=b'',
                )
            if kind == 'storageclass':
                if self.sc_error is not None:
                    if check:
                        raise RuntimeError(self.sc_error)
                    return SimpleNamespace(returncode=1, stdout=b'', stderr=self.sc_error.encode())
                name = arguments[2]
                if self.storage_class and name == self.storage_class:
                    sc = {
                        'metadata': {'name': name},
                        'provisioner': self.provisioner,
                        'allowVolumeExpansion': self.allow_expansion,
                    }
                    return SimpleNamespace(returncode=0, stdout=json.dumps(sc).encode(), stderr=b'')
                return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
            if kind in ('pod', 'pods'):
                if len(arguments) >= 3 and not arguments[2].startswith('-'):
                    pod = self.pods.get(arguments[2])
                    if pod is None:
                        if '--ignore-not-found' in arguments:
                            return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
                        raise RuntimeError('Error from server (NotFound): pods not found')
                    return SimpleNamespace(returncode=0, stdout=json.dumps(pod).encode(), stderr=b'')
                return SimpleNamespace(
                    returncode=0,
                    stdout=json.dumps({'items': list(self.pods.values())}).encode(),
                    stderr=b'',
                )
            if kind in ('pvc', 'persistentvolumeclaims'):
                if len(arguments) >= 3 and not arguments[2].startswith('-'):
                    claim = self.claims.get(arguments[2])
                    if claim is None:
                        if '--ignore-not-found' in arguments:
                            return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
                        raise RuntimeError('Error from server (NotFound): pvc not found')
                    return SimpleNamespace(returncode=0, stdout=json.dumps(claim).encode(), stderr=b'')
                return SimpleNamespace(
                    returncode=0,
                    stdout=json.dumps({'items': list(self.claims.values())}).encode(),
                    stderr=b'',
                )
            if kind in ('pv', 'persistentvolumes'):
                name = arguments[2]
                pv = self.pvs.get(name)
                if pv is None:
                    if '--ignore-not-found' in arguments:
                        return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
                    raise RuntimeError('Error from server (NotFound): pv not found')
                return SimpleNamespace(returncode=0, stdout=json.dumps(pv).encode(), stderr=b'')
            if kind in ('node', 'nodes'):
                return SimpleNamespace(
                    returncode=0,
                    stdout=json.dumps({'items': list(self.nodes.values())}).encode(),
                    stderr=b'',
                )
        elif verb == 'patch' and arguments[1] in ('pvc', 'pod'):
            if arguments[1] == 'pvc' and self.patch_error is not None:
                err = self.patch_error
                if isinstance(err, Exception):
                    raise err
                raise RuntimeError(err)
            store = self.claims if arguments[1] == 'pvc' else self.pods
            target = store[arguments[2]]
            patch_data = json.loads(arguments[arguments.index('-p') + 1])
            preconditions = patch_data.get('metadata') or {}
            if preconditions.get('uid') not in (None, target['metadata']['uid']):
                raise RuntimeError('Error from server (Conflict): uid precondition failed')
            merge_patch(target, patch_data)
            return SimpleNamespace(returncode=0, stdout=json.dumps(target).encode(), stderr=b'')
        elif verb == 'annotate' and arguments[1] in ('pvc', 'pod'):
            store = self.claims if arguments[1] == 'pvc' else self.pods
            key, value = arguments[3].split('=', 1)
            store[arguments[2]]['metadata'].setdefault('annotations', {})[key] = value
            return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
        raise AssertionError('unexpected kube call: ' + repr(arguments))

    def call_http(self, method, path, body=None):
        raw_body = json.dumps(body).encode() if body is not None else b''
        headers = {'Authorization': 'Bearer ' + self.token}
        if body is not None:
            headers['Content-Type'] = 'application/json'
            headers['Content-Length'] = str(len(raw_body))

        class InProcessHandler(Handler):
            def __init__(self, runner):
                self.server = SimpleNamespace(runner=runner)
                self.command = method
                self.path = path
                self.headers = headers
                self.rfile = io.BytesIO(raw_body)
                self.wfile = io.BytesIO()
                self.status = None
                self.response_headers = {}

            def send_response(self, code, message=None):
                self.status = code

            def send_header(self, keyword, value):
                self.response_headers[keyword] = value

            def end_headers(self):
                pass

        handler = InProcessHandler(self)
        handler.respond()
        return handler.status, json.loads(handler.wfile.getvalue().decode())


class NodeGuardStorageTest(unittest.TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)
        self.pods_root = self.root / 'kubelet-pods'
        self.pod_uid = str(uuid4())
        self.pv_name = 'pvc-' + str(uuid4())
        self.mount = self.pods_root / self.pod_uid / 'volumes' / 'kubernetes.io~csi' / self.pv_name / 'mount'
        self.mount.mkdir(parents=True)
        self.mountinfo = self.root / 'mountinfo'
        self.mountinfo.write_text(
            f'42 1 259:1 / {self.mount} rw,relatime shared:1 - ext4 /dev/topolvm/vol rw\n'
        )

    def test_reads_mounted_rw_claim_statvfs_and_verifies_volume_name(self):
        fake_stat = SimpleNamespace(f_blocks=1000, f_bfree=600, f_bavail=550, f_frsize=4096)
        with patch.object(node_guard, 'KUBELET_PODS', self.pods_root), \
             patch.object(node_guard, 'MOUNTINFO', self.mountinfo), \
             patch.object(node_guard.os, 'statvfs', return_value=fake_stat):
            sample = node_guard.read_storage_usage(self.pod_uid, self.pv_name)
        self.assertEqual(sample['volume_name'], self.pv_name)
        self.assertEqual(sample['capacity_bytes'], 1000 * 4096)
        self.assertEqual(sample['used_bytes'], 400 * 4096)
        self.assertEqual(sample['available_bytes'], 550 * 4096)
        self.assertIsInstance(sample['sampled_at'], float)

    def test_refuses_unmounted_readonly_wrong_volume_or_symlink(self):
        with patch.object(node_guard, 'KUBELET_PODS', self.pods_root), \
             patch.object(node_guard, 'MOUNTINFO', self.mountinfo):
            with self.assertRaisesRegex(ValueError, 'does not match'):
                node_guard.read_storage_usage(self.pod_uid, 'pvc-other')
            with self.assertRaisesRegex(ValueError, 'required'):
                node_guard.read_storage_usage(self.pod_uid, '')

            self.mountinfo.write_text(
                f'42 1 259:1 / {self.mount} ro,relatime shared:1 - ext4 /dev/topolvm/vol ro\n'
            )
            with self.assertRaisesRegex(ValueError, 'read-write'):
                node_guard.read_storage_usage(self.pod_uid, self.pv_name)

            self.mountinfo.write_text('42 1 259:1 / /other rw,relatime - ext4 /dev/sda1 rw\n')
            with self.assertRaisesRegex(ValueError, 'not mounted'):
                node_guard.read_storage_usage(self.pod_uid, self.pv_name)

            self.mount.rmdir()
            self.mount.symlink_to(self.root)
            with self.assertRaisesRegex(ValueError, 'unsafe persistent volume mount'):
                node_guard.read_storage_usage(self.pod_uid, self.pv_name)

    def test_handle_v2_storage_usage_validates_live_binding_and_claim(self):
        guard_state = self.root / 'guard'
        area = str(uuid4())
        cid = 'a' * 64
        pod_name = 'scratch-' + area.replace('-', '') + '0' * 16
        request = {
            'protocol': 'aidash-runner/2',
            'action': 'v2_storage_usage',
            'container_id': cid,
            'pod_uid': self.pod_uid,
            'area_id': area,
            'epoch': 1,
            'pod_name': pod_name,
            'container_name': 'execution',
            'image': 'helper@sha256:' + 'b' * 64,
            'volume_name': self.pv_name,
        }
        fake_stat = SimpleNamespace(f_blocks=512, f_bfree=256, f_bavail=200, f_frsize=4096)
        with patch.object(node_guard, 'ROOT', guard_state), \
             patch.object(node_guard, 'KUBELET_PODS', self.pods_root), \
             patch.object(node_guard, 'MOUNTINFO', self.mountinfo), \
             patch.object(node_guard.os, 'statvfs', return_value=fake_stat), \
             patch.object(node_guard, 'validate', return_value=(cid, self.pod_uid, area, {'status': 'running', 'pid': 42})):
            result = node_guard.handle(request)
        self.assertEqual(result['volume_name'], self.pv_name)
        self.assertEqual(result['capacity_bytes'], 512 * 4096)
        self.assertEqual(result['used_bytes'], 256 * 4096)
        self.assertEqual(result['available_bytes'], 200 * 4096)

        with patch.object(node_guard, 'ROOT', guard_state), \
             patch.object(node_guard, 'validate', return_value=(cid, self.pod_uid, area, {'status': 'stopped', 'pid': 0})):
            with self.assertRaisesRegex(ValueError, 'live Execution Pod'):
                node_guard.handle(request)


class AdaptiveStorageTest(unittest.TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.addCleanup(self.folder.cleanup)
        self.root = Path(self.folder.name)
        self.cluster = FakeCluster(self.root)
        self.cluster.add_node('node-a')
        self.cluster.add_node('node-b')

    def place_live_layer(self, *, pod_id=None, generation=1, layer_id=None, node_name='node-a',
                         storage_bytes=2 * GiB, used_bytes=256 * MiB, available_bytes=1600 * MiB,
                         capacity_bytes=1950 * MiB, lease_offset=25, device_class=None):
        binding = make_binding(pod_id=pod_id, generation=generation, layer_id=layer_id,
                               storage_bytes=storage_bytes)
        pod_uid = str(uuid4())
        claim_uid = str(uuid4())
        pv_name = 'pvc-' + binding['layer_id']
        pod = make_pod(binding, pod_uid=pod_uid, node_name=node_name)
        claim = make_claim(binding, claim_uid=claim_uid, volume_name=pv_name,
                           requested_bytes=storage_bytes, provisioned_bytes=storage_bytes)
        pv = make_pv(pv_name, claim['metadata']['name'], claim_uid, node_name=node_name,
                     device_class=device_class)
        self.cluster.pods[pod['metadata']['name']] = pod
        self.cluster.claims[claim['metadata']['name']] = claim
        self.cluster.pvs[pv_name] = pv
        self.cluster.usage_by_pod[pod_uid] = {
            'volume_name': pv_name,
            'capacity_bytes': capacity_bytes,
            'used_bytes': used_bytes,
            'available_bytes': available_bytes,
            'sampled_at': NOW,
        }
        if lease_offset > 0:
            self.cluster.task_pods.deadlines[(binding['pod_id'], generation)] = int(time.time()) + lease_offset
        return binding, pod, claim, pv

    def test_storage_capacity_reports_per_pool_free_bytes_and_not_other_node(self):
        b_a, pod_a, claim_a, pv_a = self.place_live_layer(node_name='node-a', used_bytes=300 * MiB)
        b_a2, pod_a2, claim_a2, pv_a2 = self.place_live_layer(node_name='node-a', used_bytes=100 * MiB)
        b_b, pod_b, claim_b, pv_b = self.place_live_layer(node_name='node-b', used_bytes=500 * MiB)

        self.cluster.csi_capacities = [
            {
                'storageClassName': 'topolvm',
                'nodeTopology': {'matchLabels': {'topology.topolvm.io/node': 'node-a'}},
                'capacity': str(4 * GiB),
                'maximumVolumeSize': str(4 * GiB),
            },
            {
                'storageClassName': 'topolvm',
                'nodeTopology': {'matchLabels': {'topology.topolvm.io/node': 'node-b'}},
                'capacity': str(500 * GiB),
                'maximumVolumeSize': str(500 * GiB),
            },
        ]
        now = time.time()
        self.cluster.task_pods.sample_storage(now=now)
        with patch('task_pods.time.time', return_value=now + 5):
            status, body = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertEqual(status, 200)
        self.assertEqual(body['largest_free_bytes'], 500 * GiB)
        self.assertTrue(body['adaptive'])
        self.assertEqual(body['minimum_bytes'], GiB)
        self.assertEqual(body['unit_bytes'], GiB)

        by_layer = {row['layer_id']: row for row in body['layers']}
        self.assertEqual(set(by_layer), {b_a['layer_id'], b_a2['layer_id'], b_b['layer_id']})
        # Same physical pool on node-a shares pool_id and node-a's 4 GiB free space (never node-b's 500 GiB).
        self.assertEqual(by_layer[b_a['layer_id']]['pool_id'], by_layer[b_a2['layer_id']]['pool_id'])
        self.assertNotEqual(by_layer[b_a['layer_id']]['pool_id'], by_layer[b_b['layer_id']]['pool_id'])
        self.assertEqual(by_layer[b_a['layer_id']]['free_bytes'], 4 * GiB)
        self.assertEqual(by_layer[b_a2['layer_id']]['free_bytes'], 4 * GiB)
        self.assertEqual(by_layer[b_b['layer_id']]['free_bytes'], 500 * GiB)
        self.assertEqual(by_layer[b_a['layer_id']]['observed_at'], int(now))
        self.assertEqual(by_layer[b_a['layer_id']]['used_bytes'], 300 * MiB)
        self.assertEqual(by_layer[b_a['layer_id']]['requested_bytes'], 2 * GiB)
        self.assertEqual(by_layer[b_a['layer_id']]['provisioned_bytes'], 2 * GiB)

        # If node-a's CSI entry disappears, node-a must report free_bytes=None, never node-b's 500 GiB.
        self.cluster.csi_capacities = [self.cluster.csi_capacities[1]]
        with patch('task_pods.time.time', return_value=now + 6):
            status, body = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertEqual(status, 200)
        by_layer = {row['layer_id']: row for row in body['layers']}
        self.assertIsNone(by_layer[b_a['layer_id']]['free_bytes'])
        self.assertEqual(by_layer[b_b['layer_id']]['free_bytes'], 500 * GiB)

    def test_transient_csi_failure_still_reports_fresh_cached_samples_with_null_free_bytes(self):
        binding, _, _, _ = self.place_live_layer(node_name='node-a', used_bytes=400 * MiB)
        self.cluster.csi_capacities = [{
            'storageClassName': 'topolvm',
            'nodeTopology': {'matchLabels': {'topology.topolvm.io/node': 'node-a'}},
            'capacity': str(8 * GiB),
            'minimumVolumeSize': str(2 * GiB),
        }]
        now = time.time()
        self.cluster.task_pods.sample_storage(now=now)
        with patch('task_pods.time.time', return_value=now + 1):
            _, initial = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertTrue(initial['adaptive'])
        self.assertEqual(initial['minimum_bytes'], 2 * GiB)

        # Transient CSIStorageCapacity read failure: cached layer stays reported with free_bytes=null.
        self.cluster.csi_error = 'apiserver unavailable'
        with patch('task_pods.time.time', return_value=now + 12):
            status, during_csi_outage = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertEqual(status, 200)
        self.assertIsNone(during_csi_outage['largest_free_bytes'])
        self.assertTrue(during_csi_outage['adaptive'])
        self.assertEqual(len(during_csi_outage['layers']), 1)
        layer = during_csi_outage['layers'][0]
        self.assertEqual(layer['layer_id'], binding['layer_id'])
        self.assertIsNone(layer['free_bytes'])
        self.assertEqual(layer['used_bytes'], 400 * MiB)

        # After 30s without a fresh statvfs sample, stale cache is dropped.
        with patch('task_pods.time.time', return_value=now + 31):
            _, stale = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertEqual(stale['layers'], [])

    def test_adaptive_false_without_guard_online_expansion_or_trustworthy_csi(self):
        self.cluster.csi_capacities = [{
            'storageClassName': 'topolvm',
            'nodeTopology': {'matchLabels': {'topology.topolvm.io/node': 'node-a'}},
            'capacity': str(10 * GiB),
        }]
        # 1. No online expansion on StorageClass.
        self.cluster.allow_expansion = False
        self.assertFalse(self.cluster.execution_pods.storage_capacity()['adaptive'])

        # 2. Online expansion present, but no node_guard.
        self.cluster.allow_expansion = True
        self.cluster.config['node_guard_enabled'] = False
        self.assertFalse(self.cluster.execution_pods.storage_capacity()['adaptive'])

        # 3. Guard + expansion present, but topolvm CSI entry lacks nodeTopology (untrustworthy).
        self.cluster.config['node_guard_enabled'] = True
        self.cluster.csi_capacities = [{'storageClassName': 'topolvm', 'capacity': str(10 * GiB)}]
        self.assertFalse(self.cluster.execution_pods.storage_capacity()['adaptive'])

        # 4. Empty CSIStorageCapacity list (driver publishes nothing).
        self.cluster.csi_capacities = []
        self.assertFalse(self.cluster.execution_pods.storage_capacity()['adaptive'])

        # 5. CSI query fails on fresh runner (never verified trustworthy).
        self.cluster.csi_error = 'unavailable'
        self.assertFalse(self.cluster.execution_pods.storage_capacity()['adaptive'])

    def test_sampling_requires_same_pod_uid_live_lease_and_verified_claim(self):
        binding, pod, claim, pv = self.place_live_layer(node_name='node-a')
        now = time.time()
        self.cluster.task_pods.sample_storage(now=now)
        key = (binding['pod_id'], binding['pod_generation'])
        self.assertIn(key, self.cluster.task_pods.storage_samples)

        # Expired lease drops sample.
        self.cluster.task_pods.deadlines[key] = now - 1
        self.cluster.task_pods.sample_storage(now=now)
        self.assertNotIn(key, self.cluster.task_pods.storage_samples)

        # Restore lease, but change Pod UID relative to incarnation -> drops sample.
        self.cluster.task_pods.deadlines[key] = now + 30
        original_uid = pod['metadata']['uid']
        pod['metadata']['uid'] = str(uuid4())
        self.cluster.task_pods.sample_storage(now=now)
        self.assertNotIn(key, self.cluster.task_pods.storage_samples)

        # Restore Pod UID, mismatch PV claimRef.uid -> drops sample.
        pod['metadata']['uid'] = original_uid
        pv['spec']['claimRef']['uid'] = str(uuid4())
        self.cluster.task_pods.sample_storage(now=now)
        self.assertNotIn(key, self.cluster.task_pods.storage_samples)

    def test_sampling_retains_fresh_sample_on_transient_guard_error_without_affecting_observations(self):
        binding, pod, _, _ = self.place_live_layer(node_name='node-a')
        key = (binding['pod_id'], binding['pod_generation'])
        now = time.time()
        self.cluster.task_pods.sample_storage(now=now)
        self.cluster.guard_error = RuntimeError('guard exec timed out')
        # The observation poll and its lease renewal stay independent of guard sampling failures.
        task_pods = self.cluster.task_pods
        task_pods.watch.replace('pods', [pod])
        task_pods.deadlines.pop(key)
        report = task_pods.observations(task_pods.watch.boot, 0)
        self.assertEqual(len(report['snapshot']['pods']), 1)
        self.assertTrue(report['snapshot']['pods'][0]['ready'])
        self.assertGreater(task_pods.deadlines[key], now)
        # Fresh sample from 10s ago is still served during a single transient guard error.
        self.cluster.task_pods.sample_storage(now=now + 10)
        self.assertIn((binding['pod_id'], binding['pod_generation']), self.cluster.task_pods.storage_samples)

    def test_expand_route_patches_pvc_idempotently_and_reuses_same_generation_fence(self):
        binding, pod, claim, pv = self.place_live_layer(node_name='node-a', storage_bytes=2 * GiB)
        pool_id = pv_pool_id(pv, claim, pod)
        journal_dir = self.cluster.task_pods.root / binding['pod_id'] / allocation_key(binding)
        # Seed an existing command journal record to confirm it survives expansion untouched.
        cmd_path = journal_dir / 'execution-v2' / (str(uuid4()) + '.json')
        cmd_path.parent.mkdir(parents=True, exist_ok=True)
        save(cmd_path, {
            'operation_id': cmd_path.stem,
            'scratch_space_id': allocation_key(binding),
            'status': 'running',
            'pod_uid': pod['metadata']['uid'],
        })

        # Compute real Pod spec-digest at 2 GiB so /v2/pods/ensure at 4 GiB proves spec-digest invariance.
        import hashlib
        from execution_pod import execution_manifests
        ensure_settings = {
            'scratch_space_id': allocation_key(binding),
            'placement': binding,
            'image': 'guest@sha256:' + 'e' * 64,
            'cpu': 1,
            'memory_bytes': 2 * GiB,
            'capacity_bytes': 2 * GiB,
            'docker_enabled': False,
        }
        _, real_pod = execution_manifests(ensure_settings, self.cluster.config)
        spec_copy = json.loads(json.dumps(real_pod['spec']))
        spec_copy['initContainers'][1]['env'] = [
            item for item in spec_copy['initContainers'][1]['env'] if item['name'] != 'AIDASH_RESET_REQUEST'
        ]
        pod['metadata']['annotations']['aidash.run/spec-digest'] = hashlib.sha256(
            json.dumps(spec_copy, sort_keys=True, separators=(',', ':')).encode()
        ).hexdigest()
        pod['spec']['initContainers'] = real_pod['spec']['initContainers']
        pod['spec']['containers'] = real_pod['spec']['containers']

        payload = {
            'pod_id': binding['pod_id'],
            'generation': binding['pod_generation'],
            'layer_id': binding['layer_id'],
            'claim_uid': claim['metadata']['uid'],
            'pool_id': pool_id,
            'target_bytes': 4 * GiB,
        }
        status, reply = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual(status, 200)
        self.assertEqual(reply['target_bytes'], 4 * GiB)
        self.assertEqual(reply['requested_bytes'], 4 * GiB)
        self.assertEqual(reply['provisioned_bytes'], 2 * GiB)
        self.assertEqual(claim['spec']['resources']['requests']['storage'], str(4 * GiB))
        # The claim holds the new size; the Runner records none of its own (#1731).
        self.assertFalse((journal_dir / 'storage.json').exists())
        # Pod was never deleted or recreated, and command journal is preserved.
        self.assertFalse(any(call[0] == 'delete' for call in self.cluster.kube_calls))
        self.assertTrue(cmd_path.exists())

        # Idempotent retry does not issue a second PVC patch.
        patch_count_before = sum(1 for call in self.cluster.kube_calls if call[0] == 'patch')
        status, retry_reply = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual(status, 200)
        self.assertEqual(retry_reply['requested_bytes'], 4 * GiB)
        patch_count_after = sum(1 for call in self.cluster.kube_calls if call[0] == 'patch')
        self.assertEqual(patch_count_after, patch_count_before)

        # #1579 fence reuse: same generation with 4 GiB is accepted on commands/submit & pods/ensure;
        # stale 2 GiB placement is refused.
        grown_binding = dict(binding, capacity=dict(binding['capacity'], storage_bytes=4 * GiB))
        lease = int(time.time()) + 25
        dispatched = []
        self.cluster.task_pods.request(
            binding['task_id'],
            '/v2/commands/submit',
            {'placement': grown_binding, 'lease_expires_at': lease},
            lambda controller, _path, _body: dispatched.append((controller.backend.root, controller.backend.binding)) or {},
        )
        self.assertEqual(dispatched, [(journal_dir, binding)])
        with self.assertRaises(ExecutionPodError) as stale_err:
            self.cluster.task_pods.request(
                binding['task_id'],
                '/v2/commands/submit',
                {'placement': binding, 'lease_expires_at': lease},
                lambda *_args: {},
            )
        self.assertEqual(stale_err.exception.code, 'stale_generation')
        self.assertEqual(stale_err.exception.detail['reason'], 'placement_storage_changed')

        # /v2/pods/ensure at the expanded size reuses the same admitted Pod without restarting it.
        controller = self.cluster.task_pods.controller(binding)
        controller.touch_space(allocation_key(binding))
        controller._set_admitted_uid(allocation_key(binding), pod['metadata']['uid'])
        with patch.object(controller, '_pod_receipt', return_value={'pod': pod['metadata']['name'], 'claim': claim['metadata']['name'], 'image_changed': False}) as receipt:
            ensured = self.cluster.task_pods.request(
                binding['task_id'],
                '/v2/pods/ensure',
                {'placement': grown_binding, 'capacity_bytes': 4 * GiB, 'lease_expires_at': lease,
                 'image': 'guest@sha256:' + 'e' * 64, 'cpu': 1, 'memory_bytes': 2 * GiB, 'docker_enabled': False},
                lambda c, _path, body: c.ensure(body),
            )
        receipt.assert_called_once()
        self.assertEqual(ensured['protocol'], 'aidash-runner/3')
        self.assertFalse(any(call[0] == 'delete' for call in self.cluster.kube_calls))

    def test_expand_rejects_shrink_stale_wrong_claim_wrong_pool_and_expired_lease(self):
        binding, pod, claim, pv = self.place_live_layer(node_name='node-a', storage_bytes=3 * GiB)
        pool_id = pv_pool_id(pv, claim, pod)
        base = {
            'pod_id': binding['pod_id'],
            'generation': binding['pod_generation'],
            'layer_id': binding['layer_id'],
            'claim_uid': claim['metadata']['uid'],
            'pool_id': pool_id,
            'target_bytes': 4 * GiB,
        }
        # Shrink (< 3 GiB)
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(base, target_bytes=2 * GiB))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        # Wrong claim_uid
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(base, claim_uid=str(uuid4())))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        # Wrong pool_id
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(base, pool_id='other:pool'))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        # Stale generation
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(base, generation=2))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        # Expired lease
        self.cluster.task_pods.deadlines[(binding['pod_id'], binding['pod_generation'])] = int(time.time()) - 1
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', base)
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        self.assertEqual(err['detail']['reason'], 'lease_expired')

    def test_expand_reconciles_from_the_claim_after_uncertain_failure_and_runner_restart(self):
        binding, pod, claim, pv = self.place_live_layer(node_name='node-a', storage_bytes=2 * GiB)
        pool_id = pv_pool_id(pv, claim, pod)
        payload = {
            'pod_id': binding['pod_id'],
            'generation': binding['pod_generation'],
            'layer_id': binding['layer_id'],
            'claim_uid': claim['metadata']['uid'],
            'pool_id': pool_id,
            'target_bytes': 5 * GiB,
        }

        def files():
            return [path for path in self.root.rglob('*') if path.is_file()]

        # 1. A definitive API refusal answers a rejected receipt; the claim keeps its size.
        self.cluster.patch_error = 'Error from server (Forbidden): exceeded quota'
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual((status, err), (200, dict(payload, rejected=True, requested_bytes=2 * GiB,
                                                   provisioned_bytes=2 * GiB)))
        self.assertEqual(files(), [])

        # 2. An uncertain failure (timeout) leaves nothing behind but the claim itself.
        self.cluster.patch_error = TimeoutError('apiserver request timed out')
        status, _ = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual(status, 503)
        self.assertEqual(files(), [])

        # Runner restart (fresh TaskPods instance) + the server's lease.
        self.cluster.patch_error = None
        self.cluster.task_pods = TaskPods(self.cluster.runner)
        self.cluster.task_pods.confirm((binding['pod_id'], binding['pod_generation']), int(time.time()) + 30)

        # Retrying the same 5 GiB request reconciles the PVC patch cleanly.
        status, reply = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual(status, 200)
        self.assertEqual(reply['requested_bytes'], 5 * GiB)
        self.assertEqual(claim['spec']['resources']['requests']['storage'], str(5 * GiB))

        # The claim is the record: a smaller target is refused against it, the same one is a no-op.
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(payload, target_bytes=4 * GiB))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))
        self.assertEqual(err['detail']['reason'], 'placement_storage_changed')
        patches = sum(1 for call in self.cluster.kube_calls if call[0] == 'patch')
        status, reply = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual((status, reply['requested_bytes']), (200, 5 * GiB))
        self.assertEqual(sum(1 for call in self.cluster.kube_calls if call[0] == 'patch'), patches)
        self.assertEqual(files(), [])

    def test_expand_rejects_pod_uid_change_and_invalid_inputs_and_updates_storage_capacity_view(self):
        self.cluster.config['max_capacity_bytes'] = 10 * GiB
        binding, pod, claim, pv = self.place_live_layer(node_name='node-a', storage_bytes=2 * GiB)
        pool_id = pv_pool_id(pv, claim, pod)
        self.cluster.csi_capacities = [{
            'storageClassName': 'topolvm',
            'nodeTopology': {'matchLabels': {'topology.topolvm.io/node': 'node-a'}},
            'capacity': str(20 * GiB),
        }]
        now = time.time()
        self.cluster.task_pods.sample_storage(now=now)
        payload = {
            'pod_id': binding['pod_id'],
            'generation': binding['pod_generation'],
            'layer_id': binding['layer_id'],
            'claim_uid': claim['metadata']['uid'],
            'pool_id': pool_id,
            'target_bytes': 4 * GiB,
        }
        status, reply = self.cluster.call_http('POST', '/v3/task-pods/expand', payload)
        self.assertEqual(status, 200)
        self.assertEqual(reply['requested_bytes'], 4 * GiB)

        # GET /v2/storage-capacity immediately sees updated requested_bytes from live PVC.
        with patch('task_pods.time.time', return_value=now + 2):
            status, cap = self.cluster.call_http('GET', '/v2/storage-capacity')
        self.assertEqual(status, 200)
        self.assertEqual(cap['layers'][0]['requested_bytes'], 4 * GiB)
        self.assertEqual(cap['layers'][0]['provisioned_bytes'], 2 * GiB)

        # Exceeding max_capacity_bytes or invalid shape returns 400 invalid_request.
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(payload, target_bytes=11 * GiB))
        self.assertEqual((status, err['code']), (400, 'invalid_request'))
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', {'pod_id': binding['pod_id']})
        self.assertEqual((status, err['code']), (400, 'invalid_request'))

        # Changing the live Pod UID under the same generation is refused as stale/unavailable.
        pod['metadata']['uid'] = str(uuid4())
        status, err = self.cluster.call_http('POST', '/v3/task-pods/expand', dict(payload, target_bytes=5 * GiB))
        self.assertEqual((status, err['code']), (409, 'stale_generation'))

    def test_start_monitor_spawns_storage_thread_beside_the_watches(self):
        threads = []

        def fake_thread(**kwargs):
            threads.append(kwargs['name'])
            return SimpleNamespace(start=lambda: None)
        with patch('threading.Thread', side_effect=fake_thread):
            self.cluster.task_pods.start_monitor()
        # The server's poll renews leases now; no lease thread is left (#1731).
        self.assertNotIn('task-pod-leases', threads)
        self.assertIn('task-pod-storage', threads)
        for kind in ('pods', 'volumes', 'nodes'):
            self.assertIn('task-pod-watch-' + kind, threads)


if __name__ == '__main__':
    unittest.main()
