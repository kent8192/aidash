"""Placement for the server-owned, version 3 Task Pod protocol.

The Runner keeps no Task Pod or Task Layer state (#1731, ADR 0217). The
server sends the placement and capacity with every call; Kubernetes labels,
the Pod and claim UIDs and the in-Pod `.task-placement` fence carry the rest.
The Runner journal keeps the execution controllers' operations only.
"""

from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from uuid import UUID, uuid5

from helper_protocol import (BINARY, IMAGE_BINARY, execution_container,
                             protocol_supported, release, rust_pod, verify_pod)
from runner_log import get_logger

log = get_logger('task_pods')

STORAGE_SAMPLE_INTERVAL_SECONDS = 10
STORAGE_SAMPLE_TTL_SECONDS = 30
LOCAL_STORAGE_DRIVERS = frozenset(('topolvm.io', 'local.csi.openebs.io', 'local', 'hostPath'))
POOL_ATTRIBUTE_KEYS = frozenset((
    'topolvm.io/device-class', 'device-class', 'pool', 'poolName', 'vgName', 'storagePool',
))
# Each poll of the server renews the in-Pod exec fence of the Pods it saw by
# the lease duration: renewal every 10 s, lost at 30 s.
LEASE_SECONDS = 30
# How long a Task Layer release waits for Kubernetes to remove the claim
# before it answers purge_unconfirmed and the server repeats it.
RELEASE_WAIT_SECONDS = 10
# A Thread wipe receipt lives on the claim whose files it wiped.
THREAD_WIPE = 'aidash.run/thread-wipe-'
LAST_SHRINK = 'aidash.run/last-shrink-at'


def placement(value, task):
    # The server sends the Pod's recorded capacity with every placement.
    if not isinstance(value, dict) or (set(value) - {'patch', 'inherited', 'capacity'}) != {
        'pod_id',
        'pod_generation',
        'task_id',
        'task_generation',
        'scratch_space_id',
        'layer_id',
        'base_manifest',
        'manifest_bytes',
    }:
        raise ValueError('complete Task Pod placement required')
    if type(value['manifest_bytes']) is not int or value['manifest_bytes'] < 2:
        raise ValueError('invalid manifest size')
    if 'capacity' in value:
        capacity = value['capacity']
        if (not isinstance(capacity, dict)
                or set(capacity) != {'cpu_millis', 'memory_bytes', 'storage_bytes'}
                or any(type(v) is not int or v < 1 for v in capacity.values())):
            raise ValueError('invalid Task Pod capacity')
    for extra in ('patch', 'inherited'):
        if extra not in value:
            continue
        patch = value[extra]
        if (not isinstance(patch, dict) or set(patch) != {'id', 'digest', 'manifest_bytes'}
                or str(UUID(patch['id'])) != patch['id']
                or not re.fullmatch('[0-9a-f]{64}', patch['digest'])
                or type(patch['manifest_bytes']) is not int or patch['manifest_bytes'] < 2):
            raise ValueError('invalid layer patch')
    for key in ('pod_id', 'task_id', 'scratch_space_id', 'layer_id'):
        if str(UUID(value[key])) != value[key]:
            raise ValueError(f'invalid {key}')
    if value['task_id'] != task or not re.fullmatch('[0-9a-f]{64}', value['base_manifest']):
        raise ValueError('Task Pod route or manifest mismatch')
    for key in ('pod_generation', 'task_generation'):
        if type(value[key]) is not int or not 1 <= value[key] <= (1 << 63) - 1:
            raise ValueError(f'invalid {key}')
    return value


class OCIImageVolume:
    def volume(self, reference, root):
        return {'image': {'reference': reference, 'pullPolicy': 'IfNotPresent'}}

    def prepare(self, backend, guard, request):
        # kubelet mounted the OCI image before starting the execution container.
        return


class NodeImageCache:
    def volume(self, reference, root):
        from node_cache import digest

        image = digest(reference.rsplit('@sha256:', 1)[1])
        return {'hostPath': {'path': str(root / 'images' / image), 'type': 'DirectoryOrCreate'}}

    def prepare(self, backend, guard, request):
        cache_action(backend, guard, 'image', request, timeout=1800)


IMAGE_SOURCES = {'imageVolume': OCIImageVolume(), 'nodeCache': NodeImageCache()}



def configure_task_pod(claim, pod, settings, binding, config):
    """Keep the privileged supervisor in the verified helper image."""
    from task_pod_watch import LABEL_ADMISSION, layer_labels

    # The labels name the Execution Pod row and both generations: the
    # Runner's observations come from them, never from its journal.
    claim['metadata']['labels'] = layer_labels(binding)
    if settings.get('_admission'):
        # The disposable startup probe is no Execution Pod row.
        claim['metadata']['labels'][LABEL_ADMISSION] = 'true'
    claim['metadata']['name'] = 'task-layer-' + binding['layer_id']
    spec = pod['spec']
    next(v for v in spec['volumes'] if v['name'] == 'scratch')['persistentVolumeClaim'][
        'claimName'
    ] = claim['metadata']['name']
    node_cache = (
        Path(config['node_cache']) if 'node_cache' in config else Path('/var/lib/aidash-node-cache')
    )
    image_volume = IMAGE_SOURCES[config['resolved_image_source']].volume(
        settings['image'], node_cache
    )
    spec['volumes'] += [
        {'name': 'task-image', **image_volume},
        {
            'name': 'package-cache',
            'hostPath': {
                'path': str(node_cache / 'packages' / binding['scratch_space_id']),
                'type': 'DirectoryOrCreate',
            },
        },
        {'name': 'image-env', 'emptyDir': {'medium': 'Memory', 'sizeLimit': '256Ki'}},
        {
            'name': 'space-base',
            'hostPath': {
                'path': str(node_cache / 'spaces' / binding['scratch_space_id']),
                'type': 'DirectoryOrCreate',
            },
        },
    ]
    container = spec['containers'][0]
    container['securityContext']['readOnlyRootFilesystem'] = True
    container['volumeMounts'] += [
        {'name': 'task-image', 'mountPath': '/task-image', 'readOnly': True},
        {'name': 'package-cache', 'mountPath': '/task-packages'},
        {'name': 'image-env', 'mountPath': '/run/aidash-image', 'readOnly': True},
        {'name': 'space-base', 'mountPath': '/space-base', 'readOnly': True},
    ]
    container['env'] += [
        {'name': 'AIDASH_IMAGE_SOURCE', 'value': config['resolved_image_source']},
        {'name': 'AIDASH_IMAGE_ID', 'value': settings['image']},
        {
            'name': 'AIDASH_POD_PLACEMENT',
            'value': json.dumps(pod_identity(binding), sort_keys=True),
        },
    ]
    pod['metadata']['labels'].update(claim['metadata']['labels'])


class TaskBackend:
    """Bind all exec transports, including streamed operations, to the accepted generations."""

    def __init__(self, runner, binding, root):
        self.runner, self.binding, self.root = runner, binding, root
        self.command = runner.command
        self.environment = runner.environment

    def __getattr__(self, name):
        return getattr(self.runner, name)

    def _watch(self):
        return getattr(getattr(self.runner, 'task_pods', None), 'watch', None)

    def stopping(self, scratch_space_id, reason):
        """The controller is about to stop this Pod; its end is reported with this reason."""
        from control import scratch_resource_name

        watch = self._watch()
        if watch is not None:
            watch.requested(scratch_resource_name(scratch_space_id), reason)

    def pod_end_reason(self, uid):
        watch = self._watch()
        return None if watch is None else watch.end_reasons.get(uid)

    def terminate_execution_pod(self, guard):
        """Report the node guard's proof that the sandbox stopped (termination_confirmed)."""
        result = self.runner.terminate_execution_pod(guard)
        watch = self._watch()
        if watch is not None and isinstance(result, dict) and result.get('termination_confirmed') is True:
            watch.termination_confirmed(self.binding, guard['pod_uid'])
        return result

    def node_gone(self, node, uid=None):
        """Report a missing or replaced Node discovered while retiring a Task Pod.

        ``uid`` is the Node object the sandbox ran on. That object is gone, so
        every boot of it ended; without it the report names only the Node.
        """
        from task_pod_watch import node_gone

        watch = self._watch()
        if watch is not None and isinstance(node, str) and node:
            uid = uid if isinstance(uid, str) and uid else None
            watch.emit(node_gone(time.time(), node, uid))

    def prepare_helper_exec(self, arguments):
        from execution_pod import base_command, helper_command, stale_generation

        original = arguments
        arguments, bundle = self.runner.prepare_helper_exec(arguments)
        if arguments[:1] == ['exec'] and '--' in arguments and '-c' in arguments:
            if arguments[arguments.index('-c') + 1] == 'execution':
                split = arguments.index('--') + 1
                deadline = self.runner.task_pods.deadlines.get(
                    (self.binding['pod_id'], self.binding['pod_generation']), 0
                )
                # A refused streamed listener closes stdout without a port.
                # Check the original probe before the launcher hides its entry
                # point. The Pod still checks both fences at execution time.
                now = time.time()
                if deadline <= now:
                    command = original[original.index('--') + 1:]
                    probe = helper_command('probe')
                    if command == helper_command('ingress-listen') or command[:len(probe)] == probe:
                        raise stale_generation(
                            'lease_expired', 'Task Pod lease has expired',
                            pod_id=self.binding['pod_id'],
                            requested_pod_generation=self.binding['pod_generation'],
                            lease_expires_at=deadline, now=int(now),
                        )
                guard = base_command(
                    'fenced-exec', json.dumps(self.binding, sort_keys=True), str(deadline),
                    static=arguments[split] == BINARY,
                )
                arguments = arguments[:split] + guard + arguments[split:]
        return arguments, bundle

    def kube(self, arguments, data=None, timeout=45, check=True):
        arguments, bundle = self.prepare_helper_exec(arguments)
        return self.runner.kube(
            arguments, bundle + (data or b'') if bundle else data, timeout=timeout, check=check
        )


def pod_identity(binding):
    return {
        key: binding[key] for key in ('pod_id', 'pod_generation', 'layer_id', 'scratch_space_id')
    }


def fence_detail(binding, previous):
    """The requested and current generations a placement refusal compared."""
    return dict(
        pod_id=binding['pod_id'],
        requested_pod_generation=binding['pod_generation'],
        current_pod_generation=previous and previous['pod_generation'],
        requested_task_generation=binding['task_generation'],
        current_task_generation=previous and previous['task_generation'],
        requested_task_id=binding['task_id'],
        current_task_id=previous and previous['task_id'],
        layer_id=binding['layer_id'],
        current_layer_id=previous and previous['layer_id'],
    )


def allocation_key(binding):
    return 'task-' + '-'.join(str(binding[k]) for k in ('pod_id', 'pod_generation'))


def refuse_stale(path, pod, previous, binding, check):
    """Log one line for a refused placement, so a looping Stint shows which check refused it."""
    marker = (previous['pod_generation'], previous['task_generation']) if previous else None
    print(
        f"Task Pod stale_generation: route={path} pod_id={pod} "
        f"marker(pod_generation, task_generation)={marker} "
        f"request(pod_generation, task_generation)="
        f"{(binding['pod_generation'], binding['task_generation'])} check={check}",
        file=sys.stderr,
        flush=True,
    )


def checkpoint_ident(binding, checkpoint):
    """The reader name for a checkpoint: a Stint copy or the final copy of a Task generation."""
    if not isinstance(checkpoint, dict) or set(checkpoint) != {'of', 'id'}:
        raise ValueError('invalid checkpoint')
    if checkpoint['of'] == 'stint':
        stint = checkpoint['id']
        if not isinstance(stint, str) or str(UUID(stint)) != stint:
            raise ValueError('invalid checkpoint Stint')
        return stint
    if checkpoint['of'] == 'final':
        number = checkpoint['id']
        if type(number) is not int or not 1 <= number <= (1 << 63) - 1:
            raise ValueError('invalid final checkpoint')
        return str(uuid5(UUID(binding['layer_id']), 'final:%d' % number))
    raise ValueError('invalid checkpoint kind')


class TaskPods:
    def __init__(self, runner):
        import threading
        from task_pod_watch import TaskPodWatch

        self.runner = runner
        # The execution controllers' operation journals and the Space Base
        # staging live here; nothing about a Task Pod or Task Layer does.
        self.root = runner.root / 'task-pods'
        self.locks = defaultdict(threading.RLock)
        self.controllers = {}
        # The reservation, idle and request threads all touch the controller table.
        self.controllers_lock = threading.RLock()
        self.pool_workers = set()
        # In memory only. A late retry in this Runner life never warms a
        # retired Warm Pod or binds a second Pod incarnation to a generation;
        # the server's generations are the fence across restarts.
        self.pool_retired = {}
        self.incarnations = {}
        self.deadlines = {}
        self.lease_locks = defaultdict(threading.Lock)
        # Reservation samples live per Pod incarnation; the last shrink is a
        # Pod annotation, so a restart keeps the cooldown.
        self.reservation_samples = {}
        self.reservation_state = {}
        self.reservation_uids = {}
        self.unready_seen = {}
        self.resize_blocked = {}
        self.infeasible_seen = set()
        self.storage_samples = {}
        self.storage_lock = threading.Lock()
        # Keep helper manifest verification off the observation/watch path and key
        # cached results to the exact Pod incarnation and helper release.
        self.helper_verify_lock = threading.Lock()
        self.helper_verifications = {}
        self.helper_verify_futures = {}
        self.helper_verify_pool = ThreadPoolExecutor(max_workers=4, thread_name_prefix='helper-verify')
        self.helper_verify_timeout = 10
        self.watch = TaskPodWatch(runner)

    # Leases -----------------------------------------------------------------

    def _validate_deadline(self, key, deadline, now):
        from execution_pod import stale_generation

        if type(deadline) is not int or deadline <= now or deadline > now + 31:
            raise stale_generation(
                'lease_expired', 'Task Pod lease has expired',
                pod_id=key[0], requested_pod_generation=key[1],
                lease_expires_at=deadline if type(deadline) is int else None,
                lease_expires_at_type=None if type(deadline) is int else type(deadline).__name__,
                now=int(now), max_lease_seconds=31,
            )

    def confirm(self, key, deadline):
        now = time.time()
        self._validate_deadline(key, deadline, now)
        with self.lease_locks[key[0]]:
            self.deadlines[key] = max(self.deadlines.get(key, 0), deadline)

    def renew(self, pods, now=None, *, deadline=None):
        if deadline is None:
            deadline = int(time.time() if now is None else now) + LEASE_SECONDS
        for row in pods:
            key = (row['pod_id'], row['pod_generation'])
            if key in self.watch.ended:
                continue
            with self.lease_locks[key[0]]:
                self.deadlines[key] = max(self.deadlines.get(key, 0), deadline)

    @staticmethod
    def _pod_carries_generation(pod, binding):
        from task_pod_watch import LABEL_ADMISSION, ended, pod_labels

        if pod is None or ended(pod):
            return False
        labels = (pod.get('metadata') or {}).get('labels') or {}
        if labels.get(LABEL_ADMISSION) == 'true':
            return False
        identity = pod_labels(pod)
        if identity is None:
            return False
        pod_id, pod_generation, layer_id, task_generation = identity
        if (pod_id, pod_generation) != (binding['pod_id'], binding['pod_generation']):
            return False
        if binding.get('task_generation') is not None and (
            layer_id != binding['layer_id'] or task_generation != binding['task_generation']
        ):
            return False
        return True

    def _renew_live_pod(self, pod, binding, now=None, *, deadline=None):
        """Renew the exec lease when an authenticated call matches a live Pod's labels."""
        if not self._pod_carries_generation(pod, binding):
            return
        self.renew([binding], now, deadline=deadline)

    def observations(self, boot, after):
        """GET /v3/task-pods/observations: the watch cache and the events since `after`."""
        now = time.time()
        report = self.watch.report(boot, after, now)
        # The server polls every 10 s while it holds the leases. Its poll keeps
        # the in-Pod exec fence of every Pod it saw open for one lease.
        self.renew(report['snapshot']['pods'], min(now, report['observed_at']))
        return report

    def observe_uid(self, binding, uid):
        """Bind a generation to the first Pod incarnation this Runner saw serve it."""
        key = (binding['pod_id'], binding['pod_generation'])
        if not isinstance(uid, str) or not uid or key in self.watch.ended:
            return False
        with self.lease_locks[key[0]]:
            return self.incarnations.setdefault(key, uid) == uid

    # Kubernetes -------------------------------------------------------------

    def _get(self, kind, name):
        """The object, or None only when the API answers 404 Not Found.

        `--ignore-not-found` turns exactly a 404 into an empty answer; any
        other failure exits non-zero and raises, so a transient API error is
        never read as an absent object.
        """
        result = self.runner.kube(['get', kind, name, '-o', 'json', '--ignore-not-found'], check=True)
        if result.returncode:
            raise RuntimeError(f'reading {kind}/{name} failed: '
                               + bytes(result.stderr or b'').decode(errors='replace')[-2000:])
        return json.loads(result.stdout) if result.stdout.strip() else None

    def _list(self, kind, selector):
        listing = self.runner.kube_json(['get', kind, '-l', selector, '-o', 'json'])
        return [item for item in listing.get('items', []) if isinstance(item, dict)]

    def _pods_of(self, pod_id):
        """The labelled Pods of one Execution Pod row that may still run a sandbox."""
        from task_pod_watch import LABEL_POD, ended

        return [pod for pod in self._list('pods', LABEL_POD + '=' + pod_id) if not ended(pod)]

    def _live_pod(self, name, *, cached=False):
        from task_pod_watch import ended

        pod = self.watch.pod_named(name) if cached else None
        if pod is None:
            pod = self._get('pod', name)
        return None if pod is None or ended(pod) else pod

    def _claim(self, name):
        """The claim of this name: from the watch cache once it holds a full list, else the API."""
        if 'volumes' in self.watch.listed_at:
            return self.watch.claim_named(name)
        return self._get('pvc', name)

    def _delete_pod_uid(self, meta):
        namespace = self.runner.execution_pods.config['namespace']
        endpoint = '/api/v1/namespaces/' + namespace + '/pods/' + meta['name']
        result = self.runner.kube(
            ['delete', '--raw', endpoint, '-f', '-'],
            data=json.dumps({'preconditions': {'uid': meta['uid']}}).encode(), check=False,
        )
        return result.returncode == 0

    def _refresh(self, name, claim_name=None):
        """Put what a call just created into the watch cache before the call returns."""
        try:
            pod = self._get('pod', name)
            if pod is not None:
                self.watch.apply('pods', 'MODIFIED', pod)
            claim = self._get('pvc', claim_name) if claim_name else None
            if claim is not None:
                self.watch.apply('volumes', 'MODIFIED', claim)
        except Exception as error:
            log.warning('Task Pod cache refresh failed: ' + str(error))

    # Fences -----------------------------------------------------------------

    @staticmethod
    def _effective(recorded, binding, path):
        """The placement a live Pod was given, when the request names the same one.

        claim-task wrote that placement into the Pod once and fenced-exec
        compares it exactly, so a request that differs only in its storage
        reservation runs with the recorded one.
        """
        from execution_pod import stale_generation

        if recorded == binding:
            return binding
        if recorded is not None:
            if (path == '/v2/pods/ensure' and recorded.get('task_id') is None
                    and binding['task_id'] is not None and pod_identity(recorded) == pod_identity(binding)):
                return binding
            if 'capacity' in recorded and 'capacity' in binding:
                capacity = dict(recorded['capacity'], storage_bytes=binding['capacity']['storage_bytes'])
                if binding == dict(recorded, capacity=capacity):
                    return recorded
        refuse_stale(path, binding['pod_id'], recorded, binding, 'the live Pod holds another placement')
        raise stale_generation(
            'placement_changed', 'Task Pod placement has changed',
            **fence_detail(binding, recorded), path=path,
        )

    @staticmethod
    def _check_claim(binding, claim):
        """A claim belongs to this Layer and no newer Task generation holds it."""
        from execution_pod import ExecutionPodError, stale_generation
        from task_pod_watch import LABEL_LAYER, LABEL_SPACE, LABEL_TASK_GENERATION, generation

        labels = (claim.get('metadata') or {}).get('labels') or {}
        if labels.get(LABEL_LAYER) != binding['layer_id'] or labels.get(LABEL_SPACE) != binding['scratch_space_id']:
            raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim labels do not match placement')
        holder = generation(labels.get(LABEL_TASK_GENERATION))
        if holder is not None and binding['task_generation'] is not None and holder > binding['task_generation']:
            raise stale_generation(
                'claim_newer_task', 'A newer Task generation holds this Task Layer',
                pod_id=binding['pod_id'], layer_id=binding['layer_id'],
                requested_task_generation=binding['task_generation'], current_task_generation=holder,
            )

    @staticmethod
    def _check_storage(binding, claim):
        """Refuse a reservation smaller than the claim; a larger one is an expansion request."""
        from execution_pod import quantity_bytes, stale_generation

        if 'capacity' not in binding:
            return
        try:
            current = int(quantity_bytes(claim['spec']['resources']['requests']['storage']))
        except (KeyError, TypeError, ValueError):
            return
        requested = binding['capacity']['storage_bytes']
        if requested < current:
            raise stale_generation(
                'placement_storage_changed', 'Task Pod storage reservation has changed',
                **fence_detail(binding, None),
                requested_storage_bytes=requested, current_storage_bytes=current,
            )

    def _request_expansion(self, binding, claim):
        """Ask Kubernetes to grow the claim to a larger reservation the server sent."""
        from execution_pod import quantity_bytes
        from task_pod_watch import LABEL_LAYER

        if 'capacity' not in binding:
            return
        meta = claim.get('metadata') or {}
        try:
            current = int(quantity_bytes(claim['spec']['resources']['requests']['storage']))
        except (KeyError, TypeError, ValueError):
            return
        wanted = binding['capacity']['storage_bytes']
        ceiling = self.runner.execution_pods.config.get('max_capacity_bytes')
        if wanted <= current or (type(ceiling) is int and 0 < ceiling < wanted):
            return
        # The UID and resource version fence the write: a recreated or
        # concurrently grown claim is never touched.
        patch = {'metadata': {'uid': meta.get('uid')},
                 'spec': {'resources': {'requests': {'storage': str(wanted)}}}}
        if meta.get('resourceVersion'):
            patch['metadata']['resourceVersion'] = meta['resourceVersion']
        result = self.runner.kube(['patch', 'pvc', meta['name'], '--type=merge', '-p', json.dumps(patch),
                                   '-o', 'json'], check=False)
        if result.returncode:
            # The server's ExpandVolume reports a definitive refusal; a call
            # keeps running on the volume it has.
            log.warning('Task Layer expansion request failed: ' +
                        (result.stderr or b'').decode(errors='replace')[-300:])
            return
        try:
            updated = json.loads(result.stdout or b'null')
        except ValueError:
            return
        if isinstance(updated, dict) and LABEL_LAYER in ((updated.get('metadata') or {}).get('labels') or {}):
            self.watch.apply('volumes', 'MODIFIED', updated)

    def _refuse_other_writers(self, binding, name, path):
        """Refuse a call while another generation's Pod can still write the Layer.

        A checkpoint, a quiesce or a call whose own Pod is absent waits for
        the server to stop that generation (StopPod) or ensure this one; the
        Runner never stops a Pod on its own to serve a newer placement.
        """
        from execution_pod import stale_generation
        from task_pod_watch import LABEL_LAYER, ended

        seen = {}
        for pod in self._pods_of(binding['pod_id']) + self._list('pods', LABEL_LAYER + '=' + binding['layer_id']):
            meta = pod.get('metadata') or {}
            if not ended(pod) and meta.get('name') != name:
                seen[meta.get('uid')] = pod
        for pod in seen.values():
            recorded = self._placement_identity(pod)
            refuse_stale(path, binding['pod_id'], recorded, binding, 'another generation still runs')
            raise stale_generation(
                'placement_changed', 'Task Pod placement has changed',
                **fence_detail(binding, recorded), path=path,
                current_pod_uid=(pod.get('metadata') or {}).get('uid'),
            )

    def _label_claim(self, binding, claim):
        """Move the claim's labels to the newest placement that mounts it."""
        from task_pod_watch import LABEL_TASK_GENERATION, generation, layer_labels

        meta = claim.get('metadata') or {}
        labels = meta.get('labels') or {}
        wanted = layer_labels(binding)
        holder = generation(labels.get(LABEL_TASK_GENERATION))
        if binding['task_generation'] is None and holder is not None:
            return
        if all(labels.get(key) == value for key, value in wanted.items()):
            return
        patch = {'metadata': {'labels': wanted, 'uid': meta.get('uid')}}
        if meta.get('resourceVersion'):
            patch['metadata']['resourceVersion'] = meta['resourceVersion']
        result = self.runner.kube(['patch', 'pvc', meta['name'], '--type=merge', '-p', json.dumps(patch)],
                                  check=False)
        if result.returncode:
            # A concurrent change wins; the next call labels the claim again.
            log.warning('Task Layer claim labels not updated: ' +
                        (result.stderr or b'').decode(errors='replace')[-300:])

    def _claim_warm_pod(self, pod, binding):
        """A Warm Pod now serves a Task: its labels and placement say so."""
        from task_pod_watch import LABEL_TASK_GENERATION

        meta = pod['metadata']
        patch = {'metadata': {
            'uid': meta['uid'],
            'labels': {LABEL_TASK_GENERATION: str(binding['task_generation'])},
            'annotations': {'aidash.run/task-placement': json.dumps(binding, sort_keys=True)},
        }}
        self.runner.kube(['patch', 'pod', meta['name'], '--type=merge', '-p', json.dumps(patch)])

    # Controllers ------------------------------------------------------------

    def controller(self, binding):
        from execution_pod import ExecutionPodController

        pods = self.runner.execution_pods
        key = allocation_key(binding)
        with self.controllers_lock:
            controller = self.controllers.get(key)
            if controller is None or controller.backend.binding != binding:
                backend = TaskBackend(self.runner, binding, self.root / binding['pod_id'] / key)
                config = dict(pods.config, claim_name='task-layer-' + binding['layer_id'])
                controller = self.controllers[key] = ExecutionPodController(backend, config)
            # A warm request can cache a controller before the image probe succeeds.
            admitted = pods.admitted
            if admitted and 'resolved_image_source' in pods.config:
                controller.config['resolved_image_source'] = pods.config['resolved_image_source']
            controller.admitted = admitted
            return controller

    def observed_controllers(self):
        """The controllers of live labelled Pods that have an operation journal here."""
        from task_pod_watch import LABEL_LAYER

        pods = self.watch.live_pods() if self.watch.complete() else [
            pod for pod in self._list('pods', LABEL_LAYER)]
        for pod in pods:
            binding, _ = self._bound_pod(pod)
            if binding is None:
                continue
            key = allocation_key(binding)
            with self.controllers_lock:
                controller = self.controllers.get(key)
            if controller is None:
                if not (self.root / binding['pod_id'] / key).is_dir():
                    continue
                controller = self.controller(binding)
            yield binding, key, controller

    def allocation_list(self, space=None):
        rows = []
        for binding, key, controller in self.observed_controllers():
            if space is not None and binding['scratch_space_id'] != space:
                continue
            health = controller.allocation_health(key)
            if health['pod_uid'] or health['cause']:
                rows.append(dict(health, scratch_space_id=binding['scratch_space_id']))
        return rows

    def capacity_metrics(self):
        total = self.runner.execution_pods.capacity_metrics()
        for _, _, controller in self.observed_controllers():
            sample = controller.capacity_metrics()
            for field in ('unavailable', 'crashes_last_hour'):
                total[field].update(sample[field])
            for cause, age in sample['oldest_seconds'].items():
                total['oldest_seconds'][cause] = max(total['oldest_seconds'].get(cause, 0), age)
            total['max_crashes_last_hour'] = max(total['max_crashes_last_hour'], sample['max_crashes_last_hour'])
            for field in ('sampled', 'over_memory'):
                total[field] += sample[field]
        # The server reports orphans now (#1731); the Runner deletes none itself.
        total['orphans_deleted'] = 0
        return total

    def forget(self, binding):
        with self.controllers_lock:
            self.controllers.pop(allocation_key(binding), None)
        key = (binding['pod_id'], binding['pod_generation'])
        self.deadlines.pop(key, None)
        with self.storage_lock:
            self.storage_samples.pop(key, None)

    def _has_live_lease(self, pod_id, generation, now=None):
        current = time.time() if now is None else now
        with self.lease_locks[pod_id]:
            return self.deadlines.get((pod_id, generation), 0) > current

    def _stop_pod_object(self, pod, reason):
        """Stop one labelled Pod through the controller of the placement it was given."""
        from control import scratch_resource_name

        meta = pod['metadata']
        recorded = self._placement_identity(pod)
        if recorded is None or meta.get('name') != scratch_resource_name(allocation_key(recorded)):
            # No placement names a controller for it: delete exactly this Pod.
            self.watch.requested(meta['name'], reason)
            self._delete_pod_uid(meta)
            return
        controller = self.controller(recorded)
        controller.stop(allocation_key(recorded), reason=reason)
        self.watch.ended.add((recorded['pod_id'], recorded['pod_generation']))
        self.forget(recorded)

    # Calls ------------------------------------------------------------------

    def _refuse_retired(self, binding):
        """A late Task call never reaches a Pod generation this Runner retired from the pool."""
        from execution_pod import stale_generation

        retired = self.pool_retired.get(binding['pod_id'], 0)
        if retired >= binding['pod_generation']:
            raise stale_generation(
                'placement_retired', 'Task Pod placement retired',
                pod_id=binding['pod_id'], requested_pod_generation=binding['pod_generation'],
                retired_pod_generation=retired,
            )

    def request(self, task, path, body, dispatch):
        binding = placement(body['placement'], task)
        body = dict(body)
        # The server's generations decide a hand-over (ADR 0194, #1731); this
        # assertion is never passed on to an execution container.
        body.pop('confirmed_layer_owner', None)
        logical = binding['scratch_space_id']
        if body.get('scratch_space_id', logical) != logical:
            raise ValueError('Scratch Space differs from Task placement')
        deadline = None
        if 'lease_expires_at' in body:
            deadline = body.pop('lease_expires_at')
            self._validate_deadline(
                (binding['pod_id'], binding['pod_generation']),
                deadline,
                time.time(),
            )
        if path == '/v2/pods/ensure':
            result = self.ensure(binding, body, dispatch, deadline=deadline)
        elif path in ('/v2/pods/stop', '/v2/pods/delete'):
            return self.stop(binding, path)
        elif path == '/v2/layer/release':
            return self.release(binding, body)
        elif path == '/v2/layer/checkpoint':
            return self.checkpoint(binding, body, deadline=deadline)
        else:
            result = self.call(binding, path, body, dispatch, deadline=deadline)
        if isinstance(result, dict):
            result = dict(result)
            if result.get('scratch_space_id') == allocation_key(binding):
                result['scratch_space_id'] = logical
            if path == '/v2/pods/ensure':
                result['protocol'] = 'aidash-runner/3'
        return result

    def ensure(self, binding, body, dispatch, *, deadline=None):
        """Mount the named claim or refuse layer_gone; without one, mount or create the Layer's claim."""
        from control import scratch_resource_name
        from execution_pod import ExecutionPodError, stale_generation
        from task_pod_watch import LABEL_POD_GENERATION, generation

        claim_uid = body.pop('claim_uid', None)
        restore = body.pop('restore', None)
        fresh = body.pop('fresh', False)
        if claim_uid is not None and (not isinstance(claim_uid, str) or not 0 < len(claim_uid) <= 64):
            raise ValueError('invalid claim_uid')
        # The restored bytes arrive as the placement's patch, as before; the
        # copy's name only says where they came from.
        if restore is not None and (not isinstance(restore, str) or not 0 < len(restore) <= 128):
            raise ValueError('invalid restore')
        if type(fresh) is not bool or (fresh and restore is not None):
            raise ValueError('invalid fresh flag')
        if ('capacity' in binding and 'capacity_bytes' in body
                and body['capacity_bytes'] != binding['capacity']['storage_bytes']):
            raise ValueError('Task Layer expansion differs from reservation')
        pod_id, number = binding['pod_id'], binding['pod_generation']
        name = scratch_resource_name(allocation_key(binding))
        claim_name = 'task-layer-' + binding['layer_id']
        with self.locks[pod_id], self.watch.request():
            self._refuse_retired(binding)
            if (pod_id, number) in self.watch.ended:
                raise stale_generation(
                    'stopped_pod_needs_new_generation', 'Stopped Task Pod requires a new generation',
                    **fence_detail(binding, None),
                )
            pods = self._pods_of(pod_id)
            current = None
            for pod in pods:
                labels = pod['metadata'].get('labels') or {}
                held = generation(labels.get(LABEL_POD_GENERATION))
                if held is not None and held > number:
                    recorded = self._placement_identity(pod)
                    refuse_stale('/v2/pods/ensure', pod_id, recorded, binding, 'a newer generation runs')
                    raise stale_generation(
                        'placement_not_successor', 'Task Pod placement has changed',
                        **fence_detail(binding, recorded), current_pod_uid=pod['metadata'].get('uid'),
                    )
                if pod['metadata'].get('name') == name:
                    current = pod
            recorded = self._placement_identity(current) if current is not None else None
            effective = binding if current is None else self._effective(recorded, binding, '/v2/pods/ensure')
            claim = self._get('pvc', claim_name)
            deleting = claim is not None and (claim.get('metadata') or {}).get('deletionTimestamp')
            if claim_uid is not None and (claim is None or deleting or claim['metadata'].get('uid') != claim_uid):
                # Never mount a blank volume in place of the one the server named.
                raise ExecutionPodError('layer_gone', 'The named Task Layer claim no longer exists')
            if deleting:
                raise ExecutionPodError('pod_unavailable', 'Task Layer claim deletion is finishing')
            if claim is not None:
                self._check_claim(binding, claim)
                self._check_storage(binding, claim)
            # One writer per Layer: an older generation of this row goes first.
            for pod in pods:
                if pod is not current:
                    self._stop_pod_object(pod, 'stopped')
            if claim is not None:
                self._label_claim(binding, claim)
            if current is None:
                self.renew([effective], time.time(), deadline=deadline)
            else:
                self._renew_live_pod(current, recorded or effective, deadline=deadline)
            if current is not None and recorded is not None and recorded.get('task_id') is None and binding['task_id']:
                self._claim_warm_pod(current, binding)
            controller = self.controller(effective)
            local = dict(body, placement=effective, scratch_space_id=allocation_key(effective))
            if claim_uid is not None:
                local['claim_uid'] = claim_uid
            try:
                return dispatch(controller, '/v2/pods/ensure', local)
            finally:
                self._refresh(name, claim_name)

    def stop(self, binding, path):
        """Stop (StopPod) or delete (DeletePod) one generation; an absent one answers gone."""
        from control import scratch_resource_name

        pod_id, number = binding['pod_id'], binding['pod_generation']
        name = scratch_resource_name(allocation_key(binding))
        reason = 'stopped' if path == '/v2/pods/stop' else 'pod_lost'
        with self.locks[pod_id]:
            pod = self._get('pod', name)
            effective = binding
            if pod is not None:
                recorded = self._placement_identity(pod)
                if recorded is not None and pod_identity(recorded) == pod_identity(binding):
                    effective = recorded
            # Interrupt any open operation journal entries for this generation; an absent Pod counts as gone.
            if pod is not None or (self.root / pod_id / allocation_key(binding)).is_dir():
                controller = self.controller(effective)
                controller.stop(allocation_key(effective), reason=reason)
            self.watch.ended.add((pod_id, number))
            self.forget(binding)
            self.forget(effective)
        if pod is None:
            return {'gone': True}
        return {'stopped': True} if path == '/v2/pods/stop' else {'deleted': True}

    def release(self, binding, body):
        """Delete the Layer's claim by label and claim UID; an absent claim answers gone."""
        claim_uid = body.get('claim_uid')
        if claim_uid is not None and (not isinstance(claim_uid, str) or not 0 < len(claim_uid) <= 64):
            raise ValueError('invalid claim_uid')
        with self.locks[binding['pod_id']]:
            return self._delete_claims(binding, claim_uid)

    def _delete_claims(self, binding, claim_uid, *, skip_task_claims=False):
        from execution_pod import ExecutionPodError
        from layer_checkpoint import _pod_uses_layer
        from task_pod_watch import LABEL_LAYER, LABEL_TASK_GENERATION, ended

        layer = binding['layer_id']
        claims = [claim for claim in self._list('pvc', LABEL_LAYER + '=' + layer)
                  if claim_uid is None or (claim.get('metadata') or {}).get('uid') == claim_uid]
        if skip_task_claims:
            claims = [claim for claim in claims
                      if LABEL_TASK_GENERATION not in ((claim.get('metadata') or {}).get('labels') or {})]
        if not claims:
            return {'gone': True}
        for claim in claims:
            self._check_claim(binding, claim)
        listing = self.runner.kube_json(['get', 'pods', '-o', 'json'])
        if (listing.get('metadata') or {}).get('continue'):
            raise RuntimeError('incomplete Pod list during Task Layer release')
        namespace = self.runner.execution_pods.config['namespace']
        for claim in claims:
            meta = claim['metadata']
            users = [pod for pod in listing.get('items', [])
                     if not ended(pod) and _pod_uses_layer(pod, meta['name'], layer, set())]
            if users:
                raise ExecutionPodError('purge_unconfirmed', 'Task Layer volume is still mounted')
            volume_name = (claim.get('spec') or {}).get('volumeName')
            volume = self._get('pv', volume_name) if volume_name else None
            if volume is not None and (volume.get('spec') or {}).get('persistentVolumeReclaimPolicy') != 'Delete':
                raise ExecutionPodError('purge_unsupported', 'Persistent volume reclaim policy must be Delete')
            if meta.get('deletionTimestamp'):
                continue
            # The UID precondition never deletes a claim recreated under the same name.
            endpoint = '/api/v1/namespaces/' + namespace + '/persistentvolumeclaims/' + meta['name']
            result = self.runner.kube(['delete', '--raw', endpoint, '-f', '-'],
                                      data=json.dumps({'preconditions': {'uid': meta['uid']}}).encode(),
                                      check=False)
            detail = (result.stderr or b'').decode(errors='replace')
            if result.returncode and not re.search(r'\((NotFound|Conflict)\)', detail):
                raise RuntimeError('Task Layer claim deletion failed: ' + detail[-500:])
        deadline = time.monotonic() + RELEASE_WAIT_SECONDS
        remaining = claims
        while True:
            remaining = [claim for claim in remaining
                         if (self._get('pvc', claim['metadata']['name']) or {}).get('metadata', {}).get('uid')
                         == claim['metadata']['uid']]
            if not remaining:
                return {'released': True}
            if time.monotonic() >= deadline:
                raise ExecutionPodError('purge_unconfirmed', 'Task Layer claim deletion is pending')
            time.sleep(0.5)

    def checkpoint(self, binding, body, *, deadline=None):
        """Stream the Layer's archive as the response body; refusals come before the first byte."""
        from control import scratch_resource_name
        from layer_checkpoint import stream_archive

        if body.get('inspect_only') is True:
            raise ValueError('checkpoint inspection is gone: the server keeps the copy')
        if 'checkpoint' in body:
            ident = checkpoint_ident(binding, body['checkpoint'])
        else:
            ident = checkpoint_ident(binding, {'of': 'stint', 'id': body['stint_id']})
        name = scratch_resource_name(allocation_key(binding))
        with self.locks[binding['pod_id']]:
            pod = self._live_pod(name)
            effective = binding
            if pod is not None:
                effective = self._effective(self._placement_identity(pod), binding, '/v2/layer/checkpoint')
            self._refuse_other_writers(binding, name, '/v2/layer/checkpoint')
            claim = self._get('pvc', 'task-layer-' + binding['layer_id'])
            if claim is not None:
                self._check_claim(binding, claim)
            if pod is not None:
                self._renew_live_pod(pod, effective, deadline=deadline)
            return stream_archive(self.controller(effective), name, ident)

    def call(self, binding, path, body, dispatch, *, deadline=None):
        """Every other Task route: fenced by the live Pod's placement, dispatched to its controller."""
        from control import scratch_resource_name
        from execution_pod import stale_generation

        pod_id, number = binding['pod_id'], binding['pod_generation']
        name = scratch_resource_name(allocation_key(binding))
        claim_name = 'task-layer-' + binding['layer_id']
        ticket = thread = guard = wipe_meta = None
        if path in ('/v2/files/clear-status', '/v2/files/clear-thread') and 'wipe_ticket' in body:
            ticket = body['wipe_ticket']
            # An older Runner rejects a non-string ticket before dispatch.
            # A sibling field would instead be ignored during a rolling upgrade.
            if path == '/v2/files/clear-thread' and isinstance(ticket, dict):
                guard = ticket
                if (set(guard) != {'ticket', 'claim_uid', 'receipt'}
                        or not isinstance(guard['claim_uid'], str) or not guard['claim_uid']
                        or (guard['receipt'] is not None and not isinstance(guard['receipt'], str))):
                    raise ValueError('invalid Thread wipe precondition')
                ticket = guard['ticket']
            if not isinstance(ticket, str) or not ticket.isascii() or not ticket.isdigit():
                raise ValueError('invalid Thread wipe ticket')
            thread = str(UUID(body['thread_id']))
        if path == '/v2/layer/prune' and 'confirm_missing' in body:
            if type(body['confirm_missing']) is not bool:
                raise ValueError('invalid confirm_missing flag')
            if body['confirm_missing'] and ('digest' in body or set(body) - {
                    'placement', 'confirm_missing', 'scratch_space_id'}):
                raise ValueError('confirm_missing must only include placement and confirm_missing')
        with self.locks[pod_id]:
            self._refuse_retired(binding)
            if path == '/v2/layer/prune-chunk':
                from base_transfer import receive

                return receive(self.staging(binding), path, body)
            if path == '/v2/files/clear-status':
                if ticket is None:
                    raise ValueError('Thread wipe ticket required')
                # A fact, not a decision: a missing claim says nothing about
                # stored copies (a Stowed Layer has no claim, but restoring its
                # copy brings the Thread's files back), so only this ticket's
                # receipt on a present claim is a wipe.
                claim = self._get('pvc', claim_name)
                if claim is None:
                    return {'wiped': False, 'volume': 'absent'}
                meta = claim.get('metadata') or {}
                receipt = (meta.get('annotations') or {}).get(THREAD_WIPE + thread)
                status = {'wiped': receipt == ticket, 'volume': 'present'}
                if body.get('include_precondition') is True:
                    self._check_claim(binding, claim)
                    status['precondition'] = {'claim_uid': meta['uid'], 'receipt': receipt}
                return status
            # A generation that ended in this Runner life never reaches a Pod
            # again, even one the watch cache has not dropped yet.
            ended_here = (pod_id, number) in self.watch.ended
            pod = None if ended_here else self._live_pod(name, cached=True)
            effective = binding
            if pod is not None:
                effective = self._effective(self._placement_identity(pod), binding, path)
            elif ended_here and path not in ('/v2/files/usage', '/v2/layer/prune', '/v2/layer/quiesce'):
                raise stale_generation(
                    'pod_ended', 'Task Pod ended; waiting for a new server generation',
                    **fence_detail(binding, None), path=path,
                )
            if path == '/v2/layer/quiesce' or (pod is None and path not in ('/v2/files/usage', '/v2/layer/prune')):
                # Without its own Pod a call never acts beside another
                # generation's: only ensure moves the Layer to a placement (#1376).
                self._refuse_other_writers(binding, name, path)
            elif pod is not None and 'capacity' in binding:
                claim = self._claim(claim_name)
                if claim is not None:
                    self._check_storage(binding, claim)
                    self._request_expansion(binding, claim)
            controller = self.controller(effective)
            allocation = allocation_key(effective)
            local = dict(body, scratch_space_id=allocation)
            local.pop('placement')
            if path in ('/v2/files/usage', '/v2/layer/prune'):
                if pod is None:
                    if path == '/v2/layer/prune' and body.get('confirm_missing') is not True:
                        # A stopped successor leaves only its claim. The watch
                        # may still show the previous holder.
                        claim = self._get('pvc', claim_name)
                        if claim is not None:
                            self._check_claim(binding, claim)
                    route = '/v2/layer/usage' if path == '/v2/files/usage' else path
                    if body.get('confirm_missing') is True:
                        local['_expected_pod_names'] = [name]
                    return dispatch(controller, route, local)
                if path == '/v2/layer/prune':
                    raise ValueError('Task Pod must stop before pruning')
            if path == '/v2/files/clear-thread':
                settings = local['settings']
                if settings['scratch_space_id'] != binding['scratch_space_id']:
                    raise ValueError('thread cleanup Space mismatch')
                if guard is not None:
                    # Compare under the same Pod lock as the clear, using the
                    # API directly. The watch can still show a replaced claim.
                    claim = self._get('pvc', claim_name)
                    wipe_meta = (claim or {}).get('metadata') or {}
                    if wipe_meta.get('uid') != guard['claim_uid'] or not wipe_meta.get('resourceVersion'):
                        raise stale_generation(
                            'wipe_claim_changed', 'Thread wipe claim changed',
                            **fence_detail(binding, None), path=path,
                        )
                    self._check_claim(binding, claim)
                    current = (wipe_meta.get('annotations') or {}).get(THREAD_WIPE + thread)
                    if current == ticket:
                        return {'cleared': True}
                    if current != guard['receipt']:
                        raise stale_generation(
                            'wipe_receipt_changed', 'Thread wipe receipt changed',
                            **fence_detail(binding, None), path=path,
                        )
                    local['wipe_ticket'] = ticket
                local['settings'] = dict(settings, placement=effective, scratch_space_id=allocation)
            if pod is not None:
                self._renew_live_pod(pod, effective, deadline=deadline)
            result = dispatch(controller, path, local)
            if ticket is not None and isinstance(result, dict) and result.get('cleared') is True:
                if wipe_meta is None:
                    self.runner.kube(['annotate', 'pvc', claim_name, THREAD_WIPE + thread + '=' + ticket,
                                      '--overwrite'], check=False)
                else:
                    patch = {'metadata': {'uid': wipe_meta['uid'], 'resourceVersion': wipe_meta['resourceVersion'],
                                          'annotations': {THREAD_WIPE + thread: ticket}}}
                    written = self.runner.kube(['patch', 'pvc', claim_name, '--type=merge', '-p',
                                                json.dumps(patch)], check=False)
                    if written.returncode:
                        if not any(code in (written.stderr or b'') for code in (b'(Conflict)', b'(NotFound)')):
                            raise RuntimeError('Thread wipe receipt write failed: '
                                               + bytes(written.stderr or b'').decode(errors='replace')[-2000:])
                        raise stale_generation(
                            'wipe_publication_failed', 'Thread wipe receipt could not be confirmed',
                            **fence_detail(binding, None), path=path,
                        )
            return result

    def pool(self, body):
        """Submit idempotent pool work; observations continue during image pulling."""
        from execution_pod import stale_generation
        from task_layer import EMPTY_MANIFEST
        from task_pod_watch import LABEL_POD_GENERATION, LABEL_SPACE, LABEL_TASK_GENERATION, generation
        import threading

        pod = str(UUID(body['pod_id']))
        space = str(UUID(body['scratch_space_id']))
        number = body['generation']
        if type(number) is not int or number <= 0 or body['action'] not in ('warm', 'retire'):
            raise ValueError('invalid pool request')
        binding = dict(
            pod_id=pod,
            layer_id=pod,
            scratch_space_id=space,
            pod_generation=number,
            task_id=None,
            task_generation=None,
            base_manifest=EMPTY_MANIFEST,
            manifest_bytes=2,
        )
        settings = dict(
            body.get('settings') or {}, placement=binding, scratch_space_id=allocation_key(binding)
        )
        lock = self.locks[pod]
        job = (pod, number, body['action'])

        def held(live):
            labels = live['metadata'].get('labels') or {}
            return generation(labels.get(LABEL_POD_GENERATION)), labels

        with lock:
            pods = self._pods_of(pod)
            for live in pods:
                current, labels = held(live)
                if (LABEL_TASK_GENERATION in labels or labels.get(LABEL_SPACE) != space
                        or current is None or current > number):
                    raise stale_generation(
                        'pool_allocation_changed', 'pool allocation changed',
                        pod_id=pod, requested_pod_generation=number, current_pod_generation=current,
                        current_task_generation=generation(labels.get(LABEL_TASK_GENERATION)),
                        scratch_space_matches=labels.get(LABEL_SPACE) == space,
                    )
            retired = self.pool_retired.get(pod, 0)
            if body['action'] == 'retire':
                if retired >= number:
                    return {'retired': True}
                for live in pods:
                    self._stop_pod_object(live, 'stopped')
                self._delete_claims(binding, None, skip_task_claims=True)
                controller = self.controller(binding)
                with controller._space_lock(allocation_key(binding)):
                    controller._purge_local_state(allocation_key(binding))
                self.forget(binding)
                self.pool_retired[pod] = max(retired, number)
                return {'retired': True}
            if retired >= number:
                raise stale_generation(
                    'pool_allocation_retired', 'pool allocation retired',
                    pod_id=pod, requested_pod_generation=number, retired_pod_generation=retired,
                )
            if job in self.pool_workers:
                return {'accepted': True}
            self.pool_workers.add(job)

        def prepare():
            from control import scratch_resource_name

            try:
                with lock, self.watch.request():
                    if self.pool_retired.get(pod, 0) >= number:
                        return
                    for live in self._pods_of(pod):
                        current, labels = held(live)
                        if LABEL_TASK_GENERATION in labels or current is None or current > number:
                            return
                        if current < number:
                            self._stop_pod_object(live, 'stopped')
                    try:
                        self.controller(binding).ensure(settings)
                    finally:
                        self._refresh(scratch_resource_name(allocation_key(binding)), 'task-layer-' + pod)
            except Exception as error:
                log.warning('Task Pod pool preparation failed: ' + str(error))
            finally:
                with lock:
                    self.pool_workers.discard(job)

        threading.Thread(target=prepare, daemon=True, name='task-pod-pool').start()
        return {'accepted': True}

    # Storage ----------------------------------------------------------------

    @staticmethod
    def _pod_claim_name(pod):
        for volume in (pod.get('spec') or {}).get('volumes') or []:
            if volume.get('name') == 'scratch':
                return (volume.get('persistentVolumeClaim') or {}).get('claimName')
        return None

    def _verify_live_pod_and_claim(self, pod, binding, *, claim=None, pv=None, now=None):
        """Verify the live Pod's lease, incarnation, placement, mounted claim and bound PV."""
        from execution_pod import quantity_bytes

        meta = pod.get('metadata') or {}
        uid = meta.get('uid')
        if not uid or meta.get('deletionTimestamp'):
            return None
        status = pod.get('status') or {}
        if status.get('phase') != 'Running':
            return None
        pod_id, generation, layer_id = binding['pod_id'], binding['pod_generation'], binding['layer_id']
        if not self._has_live_lease(pod_id, generation, now) or not self.observe_uid(binding, uid):
            return None
        identity = self._placement_identity(pod)
        if identity is None or pod_identity(identity) != pod_identity(binding):
            return None
        expected_claim = 'task-layer-' + layer_id
        if self._pod_claim_name(pod) != expected_claim:
            return None
        if claim is None:
            claim = self.runner.kube_json(['get', 'pvc', expected_claim, '-o', 'json'])
        if not isinstance(claim, dict):
            return None
        claim_meta = claim.get('metadata') or {}
        claim_uid = claim_meta.get('uid')
        if not claim_uid or claim_meta.get('deletionTimestamp') or claim_meta.get('name') != expected_claim:
            return None
        claim_layer = (claim_meta.get('labels') or {}).get('aidash.run/task-layer')
        if claim_layer is not None and claim_layer != layer_id:
            return None
        claim_status = claim.get('status') or {}
        if claim_status.get('phase') != 'Bound':
            return None
        claim_spec = claim.get('spec') or {}
        volume_name = claim_spec.get('volumeName')
        if not volume_name:
            return None
        try:
            requested_bytes = int(quantity_bytes(claim_spec['resources']['requests']['storage']))
            provisioned_bytes = int(quantity_bytes(claim_status['capacity']['storage']))
        except (KeyError, ValueError, TypeError):
            return None
        if requested_bytes <= 0 or provisioned_bytes <= 0:
            return None
        if pv is None:
            pv = self.runner.kube_json(['get', 'pv', volume_name, '-o', 'json'])
        if not isinstance(pv, dict):
            return None
        claim_ref = (pv.get('spec') or {}).get('claimRef') or {}
        if claim_ref.get('uid') != claim_uid:
            return None
        if claim_ref.get('name') and claim_ref.get('name') != expected_claim:
            return None
        return {
            'pod_uid': uid,
            'claim_name': expected_claim,
            'claim_uid': claim_uid,
            'volume_name': volume_name,
            'claim': claim,
            'pv': pv,
            'requested_bytes': requested_bytes,
            'provisioned_bytes': provisioned_bytes,
            'pool_id': pv_pool_id(pv, claim, pod),
        }

    def sample_storage(self, live=None, claims=None, pvs=None, now=None):
        """Sample host statvfs usage via node_guard every 10s, separate from the observation poll."""
        now = time.time() if now is None else now
        if not hasattr(self.runner, 'guard_storage_usage'):
            return
        pods_config = getattr(getattr(self.runner, 'execution_pods', None), 'config', {})
        if pods_config.get('node_guard_enabled') is False:
            return
        if live is None:
            live = self.runner.kube_json(['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json'])
        items = [pod for pod in live.get('items', []) if isinstance(pod, dict)]
        if not items:
            with self.storage_lock:
                self.storage_samples.clear()
            return
        if claims is None:
            claims_list = self.runner.kube_json(['get', 'pvc', '-l', 'aidash.run/task-layer', '-o', 'json'])
            claims_by_name = {
                c['metadata']['name']: c
                for c in claims_list.get('items', [])
                if isinstance(c, dict) and c.get('metadata', {}).get('name')
            }
        else:
            claims_by_name = claims
        seen_keys = set()
        for pod in items:
            binding, _ = self._bound_pod(pod)
            if binding is None:
                continue
            key = (binding['pod_id'], binding['pod_generation'])
            seen_keys.add(key)
            claim_name = 'task-layer-' + binding['layer_id']
            claim = claims_by_name.get(claim_name)
            pv = None
            if isinstance(claim, dict):
                vol = (claim.get('spec') or {}).get('volumeName')
                if pvs is not None and vol:
                    pv = pvs.get(vol)
            try:
                verified = self._verify_live_pod_and_claim(pod, binding, claim=claim, pv=pv, now=now)
            except Exception as exc:
                log.warning('Task Layer claim verification failed: ' + str(exc))
                verified = None
            if verified is None:
                with self.storage_lock:
                    self.storage_samples.pop(key, None)
                continue
            status = pod.get('status') or {}
            execution = next(
                (item for item in status.get('containerStatuses') or []
                 if item.get('name') == 'execution'),
                None,
            )
            if not execution or 'running' not in (execution.get('state') or {}):
                with self.storage_lock:
                    self.storage_samples.pop(key, None)
                continue
            container_id = str(execution.get('containerID', '')).removeprefix('containerd://')
            try:
                epoch = int((pod.get('metadata', {}).get('annotations') or {}).get('aidash.run/epoch', '0'))
            except (TypeError, ValueError):
                epoch = 0
            if len(container_id) != 64 or epoch < 1 or not (pod.get('spec') or {}).get('nodeName'):
                with self.storage_lock:
                    self.storage_samples.pop(key, None)
                continue
            with self.storage_lock:
                existing = self.storage_samples.get(key)
                if existing and (
                    existing['pod_uid'] != verified['pod_uid']
                    or existing['layer_id'] != binding['layer_id']
                    or existing['claim_uid'] != verified['claim_uid']
                    or existing['volume_name'] != verified['volume_name']
                ):
                    self.storage_samples.pop(key, None)
            try:
                usage = self.runner.guard_storage_usage(
                    pod, 'execution', container_id, epoch, verified['volume_name']
                )
            except Exception as exc:
                log.warning('Task Layer storage usage guard failed: ' + str(exc))
                continue
            if (not isinstance(usage, dict)
                    or usage.get('volume_name') != verified['volume_name']
                    or any(type(usage.get(field)) is not int for field in ('capacity_bytes', 'used_bytes', 'available_bytes'))
                    or usage['capacity_bytes'] <= 0
                    or usage['used_bytes'] < 0
                    or usage['available_bytes'] < 0):
                log.warning('Task Layer storage usage guard returned invalid sample')
                continue
            sample_now = time.time() if now is None else now
            entry = {
                'pod_id': binding['pod_id'],
                'generation': binding['pod_generation'],
                'layer_id': binding['layer_id'],
                'pod_uid': verified['pod_uid'],
                'claim_name': verified['claim_name'],
                'claim_uid': verified['claim_uid'],
                'volume_name': verified['volume_name'],
                'pool_id': verified['pool_id'],
                'observed_at': int(sample_now),
                'sampled_at': sample_now,
                'capacity_bytes': usage['capacity_bytes'],
                'used_bytes': usage['used_bytes'],
                'available_bytes': usage['available_bytes'],
                'requested_bytes': verified['requested_bytes'],
                'provisioned_bytes': verified['provisioned_bytes'],
            }
            with self.storage_lock:
                self.storage_samples[key] = entry
        with self.storage_lock:
            for key in list(self.storage_samples):
                sample = self.storage_samples[key]
                age = now - sample['sampled_at']
                if key not in seen_keys or age < 0 or age > STORAGE_SAMPLE_TTL_SECONDS:
                    self.storage_samples.pop(key, None)

    def storage_layers(self, csi_listing, storage_class, *, live=None, claims=None, pvs=None, nodes=None, now=None):
        """Return verified fresh cached storage samples joined with pool free capacity."""
        now = time.time() if now is None else now
        with self.storage_lock:
            snapshot = {
                key: dict(sample)
                for key, sample in self.storage_samples.items()
                if 0 <= now - sample['sampled_at'] <= STORAGE_SAMPLE_TTL_SECONDS
            }
        if not snapshot:
            return []
        try:
            if live is None:
                live = self.runner.kube_json(['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json'])
            pods_by_name = {
                p['metadata']['name']: p
                for p in live.get('items', [])
                if isinstance(p, dict) and p.get('metadata', {}).get('name')
            }
            if claims is None:
                claims_list = self.runner.kube_json(['get', 'pvc', '-l', 'aidash.run/task-layer', '-o', 'json'])
                claims_by_name = {
                    c['metadata']['name']: c
                    for c in claims_list.get('items', [])
                    if isinstance(c, dict) and c.get('metadata', {}).get('name')
                }
            else:
                claims_by_name = claims
        except Exception as exc:
            log.warning('Task Layer live inventory check failed: ' + str(exc))
            return []
        nodes_by_name = None
        if csi_listing is not None:
            if nodes is not None:
                nodes_by_name = nodes
            else:
                try:
                    node_list = self.runner.kube_json(['get', 'nodes', '-o', 'json'])
                    nodes_by_name = {
                        n['metadata']['name']: (n.get('metadata') or {}).get('labels') or {}
                        for n in node_list.get('items', [])
                        if isinstance(n, dict) and n.get('metadata', {}).get('name')
                    }
                except Exception:
                    nodes_by_name = None
        from control import scratch_resource_name

        layers = []
        for _, sample in sorted(snapshot.items()):
            name = scratch_resource_name('task-%s-%s' % (sample['pod_id'], sample['generation']))
            pod = pods_by_name.get(name)
            if pod is None:
                continue
            binding, _ = self._bound_pod(pod)
            if binding is None or binding['layer_id'] != sample['layer_id']:
                continue
            claim = claims_by_name.get(sample['claim_name'])
            if claim is None:
                continue
            pv = pvs.get(sample['volume_name']) if pvs is not None else None
            try:
                verified = self._verify_live_pod_and_claim(pod, binding, claim=claim, pv=pv, now=now)
            except Exception:
                continue
            if (verified is None
                    or verified['pod_uid'] != sample['pod_uid']
                    or verified['claim_uid'] != sample['claim_uid']
                    or verified['volume_name'] != sample['volume_name']
                    or verified['pool_id'] != sample['pool_id']):
                continue
            free_bytes = pool_free_bytes(
                verified['pv'], verified['claim'], pod, csi_listing, storage_class,
                nodes_by_name=nodes_by_name,
            )
            layers.append({
                'pod_id': sample['pod_id'],
                'generation': sample['generation'],
                'layer_id': sample['layer_id'],
                'claim_uid': sample['claim_uid'],
                'pool_id': sample['pool_id'],
                'free_bytes': free_bytes,
                'observed_at': sample['observed_at'],
                'capacity_bytes': sample['capacity_bytes'],
                'used_bytes': sample['used_bytes'],
                'available_bytes': sample['available_bytes'],
                'requested_bytes': verified['requested_bytes'],
                'provisioned_bytes': verified['provisioned_bytes'],
            })
        return layers

    def expand(self, body):
        """Idempotently expand a live Task Layer PVC; Kubernetes UIDs fence the same generation."""
        from control import scratch_resource_name
        from execution_pod import (
            ExecutionPodController, ExecutionPodError, quantity_bytes, stale_generation,
            unprovisionable, volume_refusal,
        )

        expected_fields = {'pod_id', 'generation', 'layer_id', 'claim_uid', 'pool_id', 'target_bytes'}
        if not isinstance(body, dict) or set(body) != expected_fields:
            raise ValueError('complete Task Layer expansion payload required')
        pod_id = body['pod_id']
        layer_id = body['layer_id']
        for name, value in (('pod_id', pod_id), ('layer_id', layer_id)):
            if not isinstance(value, str) or str(UUID(value)) != value:
                raise ValueError(f'invalid {name}')
        generation = body['generation']
        if type(generation) is not int or not 1 <= generation <= (1 << 63) - 1:
            raise ValueError('invalid generation')
        claim_uid = body['claim_uid']
        pool_id = body['pool_id']
        if not isinstance(claim_uid, str) or not claim_uid:
            raise ValueError('invalid claim_uid')
        if not isinstance(pool_id, str) or not pool_id:
            raise ValueError('invalid pool_id')
        target_bytes = body['target_bytes']
        if type(target_bytes) is not int or target_bytes <= 0:
            raise ValueError('target_bytes must be a positive integer')
        max_capacity = self.runner.execution_pods.config.get('max_capacity_bytes')
        if type(max_capacity) is int and max_capacity > 0 and target_bytes > max_capacity:
            raise ValueError('target_bytes exceeds the Deployment ceiling')

        with self.locks[pod_id]:
            if (pod_id, generation) in self.watch.ended:
                raise stale_generation(
                    'pod_ended', 'Task Pod is stopped or retired',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            now = time.time()
            if not self._has_live_lease(pod_id, generation, now):
                raise stale_generation(
                    'lease_expired', 'Task Pod lease has expired',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    lease_expires_at=self.deadlines.get((pod_id, generation)), now=int(now),
                )
            pod_name = scratch_resource_name('task-%s-%s' % (pod_id, generation))
            pod = self._get('pod', pod_name)
            meta = (pod or {}).get('metadata') or {}
            if (not pod or meta.get('deletionTimestamp')
                    or (pod.get('status') or {}).get('phase') != 'Running'):
                raise stale_generation(
                    'pod_unavailable', 'Live Task Pod is unavailable for expansion',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            binding = self._placement_identity(pod)
            expected_claim = 'task-layer-' + layer_id
            if (binding is None or (binding['pod_id'], binding['pod_generation'], binding['layer_id'])
                    != (pod_id, generation, layer_id) or self._pod_claim_name(pod) != expected_claim):
                raise stale_generation(
                    'placement_changed', 'Live Pod placement does not match Task Layer',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            if not self.observe_uid(binding, meta.get('uid')):
                raise stale_generation(
                    'pod_unavailable', 'Live Task Pod is another incarnation',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            controller = self.controller(binding)
            claim = controller._get('pvc', expected_claim)
            if not claim or (claim.get('metadata') or {}).get('deletionTimestamp'):
                raise stale_generation(
                    'claim_missing', 'Task Layer claim is unavailable',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            actual_claim_uid = (claim.get('metadata') or {}).get('uid')
            if actual_claim_uid != claim_uid:
                raise stale_generation(
                    'claim_identity_changed', 'Task Layer claim identity has changed',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    requested_claim_uid=claim_uid, current_claim_uid=actual_claim_uid,
                )
            claim_status = claim.get('status') or {}
            volume_name = (claim.get('spec') or {}).get('volumeName')
            if claim_status.get('phase') != 'Bound' or not volume_name:
                raise ExecutionPodError('pod_unavailable', 'Task Layer claim is not bound')
            pv = controller._get('pv', volume_name)
            claim_ref = ((pv or {}).get('spec') or {}).get('claimRef') or {}
            if not pv or claim_ref.get('uid') != claim_uid:
                raise stale_generation(
                    'claim_identity_changed', 'Bound persistent volume does not match claim',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    requested_claim_uid=claim_uid,
                )
            actual_pool_id = pv_pool_id(pv, claim, pod)
            if actual_pool_id != pool_id:
                raise stale_generation(
                    'pool_identity_changed', 'Task Layer pool identity has changed',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    requested_pool_id=pool_id, current_pool_id=actual_pool_id,
                )
            spec_bytes = int(quantity_bytes(claim['spec']['resources']['requests']['storage']))
            status_bytes = int(quantity_bytes((claim_status.get('capacity') or {}).get('storage', spec_bytes)))
            if target_bytes < spec_bytes:
                raise stale_generation(
                    'placement_storage_changed', 'Task Layer expansion cannot shrink or trail the claim',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    target_bytes=target_bytes, current_storage_bytes=spec_bytes,
                )
            receipt = {
                'pod_id': pod_id,
                'generation': generation,
                'layer_id': layer_id,
                'claim_uid': claim_uid,
                'pool_id': pool_id,
                'target_bytes': target_bytes,
            }
            if spec_bytes == target_bytes:
                return dict(receipt, requested_bytes=spec_bytes, provisioned_bytes=status_bytes)
            # Compare the UID and resource version on the write too. A claim
            # recreated or expanded between GET and PATCH must never be touched.
            patch = {'metadata': {'uid': claim_uid},
                     'spec': {'resources': {'requests': {'storage': str(target_bytes)}}}}
            version = claim.get('metadata', {}).get('resourceVersion')
            if version:
                patch['metadata']['resourceVersion'] = version
            try:
                patched = controller.backend.kube(
                    ['patch', 'pvc', expected_claim, '--type=merge', '-p', json.dumps(patch), '-o', 'json']
                )
            except Exception as error:
                if ExecutionPodController._delete_refused(error) and unprovisionable(str(error)):
                    # Return a confirmed, unallocated refusal to the reservation
                    # owner only when the claim still shows the old request.
                    confirmed = controller._get('pvc', expected_claim)
                    if (confirmed and confirmed['metadata']['uid'] == claim_uid
                            and int(quantity_bytes(confirmed['spec']['resources']['requests']['storage'])) == spec_bytes
                            and int(quantity_bytes(confirmed['status']['capacity']['storage'])) == status_bytes):
                        return dict(body, rejected=True, requested_bytes=spec_bytes,
                                    provisioned_bytes=status_bytes)
                if unprovisionable(str(error)):
                    raise ExecutionPodError(
                        'volume_unprovisionable', volume_refusal({'capacity_bytes': target_bytes}, str(error))
                    ) from None
                raise
            stdout = getattr(patched, 'stdout', b'') or b''
            updated = json.loads(stdout) if stdout.strip() else controller._get('pvc', expected_claim)
            if isinstance(updated, dict):
                # Later calls compare their reservation with the grown claim at once.
                if 'aidash.run/task-layer' in ((updated.get('metadata') or {}).get('labels') or {}):
                    self.watch.apply('volumes', 'MODIFIED', updated)
                actual_requested = int(quantity_bytes(updated['spec']['resources']['requests']['storage']))
                actual_provisioned = int(quantity_bytes(
                    ((updated.get('status') or {}).get('capacity') or {}).get('storage', status_bytes)
                ))
            else:
                actual_requested = target_bytes
                actual_provisioned = status_bytes
            return dict(receipt, requested_bytes=actual_requested, provisioned_bytes=actual_provisioned)

    def space_staging(self, space):
        return self.root / 'base-transfer' / space

    def staging(self, binding):
        return self.space_staging(binding['scratch_space_id'])

    def materialize(self, backend, guard, request):
        from base_transfer import materialize

        materialize(backend, guard, request, self.staging(backend.binding))

    @staticmethod
    def _placement_identity(pod):
        """Parse the placement annotation without trusting path components."""
        raw = (pod.get('metadata', {}).get('annotations') or {}).get('aidash.run/task-placement')
        if not isinstance(raw, str):
            return None
        try:
            identity = json.loads(raw)
        except ValueError:
            return None
        required = ('pod_id', 'pod_generation', 'task_id', 'task_generation',
                    'scratch_space_id', 'layer_id')
        if (not isinstance(identity, dict) or any(key not in identity for key in required)
                or type(identity['pod_generation']) is not int or identity['pod_generation'] < 1):
            return None
        try:
            if str(UUID(identity['pod_id'])) != identity['pod_id']:
                return None
            if identity['task_id'] is not None and str(UUID(identity['task_id'])) != identity['task_id']:
                return None
            if str(UUID(identity['layer_id'])) != identity['layer_id']:
                return None
            if str(UUID(identity['scratch_space_id'])) != identity['scratch_space_id']:
                return None
        except (KeyError, ValueError, TypeError, AttributeError):
            return None
        return identity

    def _bound_pod(self, pod):
        """The placement a live Pod was given, when its name is that placement's."""
        from control import scratch_resource_name

        identity = self._placement_identity(pod)
        if identity is None or pod['metadata'].get('name') != scratch_resource_name(allocation_key(identity)):
            return None, None
        return identity, None

    @staticmethod
    def _reservation_reading(pod):
        from execution_pod import quantity_bytes
        from task_pod_reservation import cpu_millis

        requests = (pod.get('spec', {}).get('resources') or {}).get('requests')
        if not isinstance(requests, dict):
            return None
        try:
            return {
                'cpu_millis': cpu_millis(requests['cpu']),
                'memory_bytes': int(quantity_bytes(requests['memory'])),
            }
        except (KeyError, ValueError, TypeError):
            return None

    @staticmethod
    def _capacity_reading(pod):
        conditions = (pod.get('status', {}) or {}).get('conditions') or []
        for condition in conditions:
            if (condition.get('type') == 'PodScheduled' and condition.get('status') == 'False'
                    and condition.get('reason') == 'Unschedulable'):
                return 'unschedulable'
        for condition in conditions:
            if (condition.get('type') == 'PodResizePending' and condition.get('status') == 'True'
                    and condition.get('reason') == 'Deferred'):
                return 'resize_deferred'
        return None

    def base_observation(self, pod, compatible):
        from control import scratch_resource_name
        from helper_protocol import _extract_digest

        statuses = (pod.get('status') or {}).get('containerStatuses') or []
        status = next((c for c in statuses if c.get('name') == 'execution'), {})
        digest = _extract_digest(status.get('imageID') or '')
        uid = (pod.get('metadata') or {}).get('uid')
        if not digest or not uid:
            return None
        config = self.runner.execution_pods.config
        pending = execution_container(pod).get('image') != config.get('helper_image')
        processes = []
        first = deadline = None
        binding, _ = self._bound_pod(pod)
        if binding is not None:
            scratch = allocation_key(binding)
            controller = self.controller(binding)
            paths = controller._space_journal_paths(scratch)
            with controller.lock:
                for path in paths:
                    details = controller.journal_metadata.get(path.name)
                    if not details:
                        continue
                    _, _, _, background, end, active, owner, version = details
                    if active and owner == uid:
                        compatible = compatible and protocol_supported(version)
                        processes.append(dict(
                            operation_id=path.stem.removesuffix('.left'),
                            background=background,
                            deadline=int(end) if end is not None else None,
                        ))
            if pending or not compatible:
                space = controller._read_space_state_by_name(scratch_resource_name(scratch)) or {}
                if space.get('base_update_uid') == uid and 'base_update_since' in space:
                    first = int(space['base_update_since'])
                    deadline = first + 86400
        return dict(
            pod_uid=uid,
            base_digest=digest,
            compatible=compatible,
            compatibility_status='compatible' if compatible else 'incompatible',
            update_pending=pending,
            first_update_detected_at=first,
            update_deadline=deadline,
            immediate_update_requested=bool(config.get('base_apply_immediately', False)),
            live_processes=processes,
        )

    def _helper_verification_key(self, pod, config):
        meta = pod.get('metadata', {})
        container = execution_container(pod)
        statuses = pod.get('status', {}).get('containerStatuses', [])
        status = next((c for c in statuses if c.get('name') == 'execution'), {})
        required = config.get('required_helper_capabilities', ())
        required_key = tuple(sorted(required)) if isinstance(required, (list, tuple, set, frozenset)) else str(required)
        return (
            meta.get('name'),
            meta.get('uid'),
            container.get('image'),
            status.get('image') or '',
            status.get('imageID') or '',
            rust_pod(pod),
            config.get('helper_image'),
            config.get('helper_base_abi') or os.getenv('AIDASH_HELPER_BASE_ABI') or '',
            required_key,
        )

    def _run_helper_verification(self, key, pod, config):
        state = ('error', 'helper verification aborted')
        try:
            verify_pod(self.runner, config, pod, timeout=self.helper_verify_timeout)
            state = ('verified', None)
        except Exception as error:
            log.warning('Task Pod helper verification failed: ' + str(error))
            kind = 'refused' if isinstance(error, ValueError) and not isinstance(error, json.JSONDecodeError) else 'error'
            state = (kind, str(error))
        finally:
            with self.helper_verify_lock:
                self.helper_verifications[key] = state
                self.helper_verify_futures.pop(key, None)

    def helper_verification_status(self, pod, config):
        """Return non-blocking incarnation-bound helper verification status."""
        if not rust_pod(pod):
            try:
                verify_pod(self.runner, config, pod)
                return 'verified', None
            except Exception as error:
                log.warning('Task Pod helper verification failed: ' + str(error))
                kind = 'refused' if isinstance(error, ValueError) and not isinstance(error, json.JSONDecodeError) else 'error'
                return kind, str(error)
        key = self._helper_verification_key(pod, config)
        with self.helper_verify_lock:
            state = self.helper_verifications.get(key)
            if state is not None and state[0] == 'verified':
                return state
            existing = self.helper_verify_futures.get(key)
            if existing is None or existing.done():
                self.helper_verify_futures[key] = self.helper_verify_pool.submit(
                    self._run_helper_verification, key, pod, dict(config))
            return state if state is not None else ('pending', None)

    def wait_helper_verifications(self, timeout=5.0):
        """Wait for currently scheduled helper verification jobs (used in tests)."""
        with self.helper_verify_lock:
            futures = list(self.helper_verify_futures.values())
        for future in futures:
            future.result(timeout=timeout)

    def _prune_helper_verifications(self, present):
        with self.helper_verify_lock:
            stale = [key for key in self.helper_verifications
                     if present.get(key[0]) != key[1]]
            for key in stale:
                self.helper_verifications.pop(key, None)


    def service(self, live, now=None):
        """Apply D13 (readiness deadline) and D4-D6 (resize) each tick."""
        now = time.time() if now is None else now
        items = [pod for pod in live.get('items', []) if isinstance(pod, dict)]
        live_keys = set()
        for pod in items:
            meta = pod.get('metadata', {})
            binding, _ = self._bound_pod(pod)
            if binding is None or meta.get('deletionTimestamp'):
                continue
            status = pod.get('status', {}) or {}
            if status.get('phase') in ('Failed', 'Succeeded'):
                continue
            key = (binding['pod_id'], binding['pod_generation'])
            live_keys.add(key)
            for condition in status.get('conditions') or []:
                if (condition.get('type') == 'PodResizePending'
                        and condition.get('reason') == 'Infeasible' and key not in self.infeasible_seen):
                    # D9: Infeasible is recorded, never a capacity wait.
                    self.infeasible_seen.add(key)
                    log.warning('Task Pod resize infeasible: ' + str(condition.get('message') or ''))
            try:
                if self._startup_deadline(pod, binding, now):
                    continue
                self._resize(pod, binding, now)
            except Exception as exc:
                log.warning('Task Pod reservation service failed: ' + str(exc))
        self.infeasible_seen.intersection_update(live_keys)
        for table in (self.reservation_samples, self.reservation_state, self.resize_blocked,
                      self.reservation_uids, self.unready_seen):
            for key in list(table):
                if key not in live_keys:
                    table.pop(key, None)

    def _startup_deadline(self, pod, binding, now):
        """A Pod Running five minutes without the bootstrap receipt is stopped (D13); it ends lost."""
        from control import scratch_resource_name

        status = pod.get('status', {}) or {}
        if binding['task_id'] is None or status.get('phase') != 'Running':
            self.unready_seen.pop((binding['pod_id'], binding['pod_generation']), None)
            return False
        conditions = status.get('conditions') or []
        if any(c.get('type') == 'Ready' and c.get('status') == 'True' for c in conditions):
            self.unready_seen.pop((binding['pod_id'], binding['pod_generation']), None)
            return False
        key = (binding['pod_id'], binding['pod_generation'])
        # Count from the first unready observation, not only from startTime:
        # startTime can precede a long image pull, and a Runner restart must not
        # delete a bootstrap that just began.
        uid = pod['metadata']['uid']
        seen_uid, started = self.unready_seen.get(key, (None, now))
        if seen_uid != uid:
            started = now
            self.unready_seen[key] = (uid, now)
        observed_start = self._timestamp(status.get('startTime'))
        if observed_start is not None:
            started = max(started, observed_start)
        if now - started < 300:
            return False
        log.warning('Task Pod ran five minutes without the bootstrap receipt; deleting ' +
                    scratch_resource_name(allocation_key(binding)))
        with self.locks[binding['pod_id']]:
            self.controller(binding).stop(allocation_key(binding), reason='startup_failed')
        self.unready_seen.pop(key, None)
        return True

    @staticmethod
    def _timestamp(value):
        from datetime import datetime

        if not isinstance(value, str) or not value:
            return None
        try:
            return datetime.fromisoformat(value.replace('Z', '+00:00')).timestamp()
        except ValueError:
            return None

    @staticmethod
    def _reservation_policy(pod):
        from task_pod_reservation import RESERVATION_FIELDS

        raw = (pod.get('metadata', {}).get('annotations') or {}).get('aidash.run/task-reservation')
        if not isinstance(raw, str):
            return None
        try:
            policy = json.loads(raw)
        except ValueError:
            return None
        if (not isinstance(policy, dict) or set(policy) != set(RESERVATION_FIELDS)
                or any(type(policy[key]) is not int or policy[key] <= 0 for key in RESERVATION_FIELDS)):
            return None
        if (policy['floor_cpu_millis'] > policy['start_cpu_millis']
                or policy['floor_memory_bytes'] > policy['start_memory_bytes']):
            return None
        return policy

    @staticmethod
    def _last_shrink(pod):
        raw = (pod.get('metadata', {}).get('annotations') or {}).get(LAST_SHRINK)
        try:
            return float(raw) if isinstance(raw, str) else None
        except ValueError:
            return None

    def _resize(self, pod, binding, now):
        """One requests-only resize decision per Pod per tick (D4-D6)."""
        from execution_pod import quantity_bytes
        from task_pod_reservation import (
            ReservationSamples, cpu_millis, cpu_quantity, decide,
        )

        spec = pod.get('spec', {}) or {}
        resources = spec.get('resources') or {}
        requests = resources.get('requests') or {}
        limits = resources.get('limits') or {}
        if not isinstance(requests, dict) or not isinstance(limits, dict):
            return
        try:
            current_cpu = cpu_millis(requests['cpu'])
            current_memory = int(quantity_bytes(requests['memory']))
            capacity_cpu = cpu_millis(limits['cpu'])
            capacity_memory = int(quantity_bytes(limits['memory']))
        except (KeyError, ValueError, TypeError):
            return
        policy = self._reservation_policy(pod)
        if policy is None:
            return
        status = pod.get('status', {}) or {}
        execution = next(
            (item for item in status.get('containerStatuses') or []
             if item.get('name') == 'execution'), None
        )
        if not execution or 'running' not in (execution.get('state') or {}):
            return
        container_id = str(execution.get('containerID', '')).removeprefix('containerd://')
        try:
            epoch = int((pod.get('metadata', {}).get('annotations') or {}).get('aidash.run/epoch', '0'))
        except (TypeError, ValueError):
            return
        if len(container_id) != 64 or epoch < 1:
            return
        key = (binding['pod_id'], binding['pod_generation'])
        uid = pod.get('metadata', {}).get('uid')
        known = self.reservation_uids.get(key)
        if known is not None and known != uid:
            # A recreated Pod under the same key must not inherit the old
            # incarnation's samples, shrink cooldown or refusals.
            for table in (self.reservation_samples, self.reservation_state, self.resize_blocked):
                table.pop(key, None)
        self.reservation_uids[key] = uid
        samples = self.reservation_samples.setdefault(key, ReservationSamples())
        usage = self.runner.guard_pod_usage(pod, 'execution', container_id, epoch)
        # Timestamp with the Runner clock: the guard runs on the node and its
        # wall clock may differ by a few seconds, which would reorder samples.
        samples.add(now, usage['memory_current_bytes'], usage['cpu_usage_usec'])
        state = self.reservation_state.setdefault(key, {'last_shrink_at': self._last_shrink(pod)})
        target = decide(
            current_cpu_millis=current_cpu,
            current_memory_bytes=current_memory,
            capacity_cpu_millis=capacity_cpu,
            capacity_memory_bytes=capacity_memory,
            floor_cpu_millis=policy['floor_cpu_millis'],
            floor_memory_bytes=policy['floor_memory_bytes'],
            samples=samples,
            now=now,
            last_shrink_at=state.get('last_shrink_at'),
        )
        if target is None:
            return
        wanted = (target['cpu_millis'], target['memory_bytes'])
        blocked = self.resize_blocked.get(key)
        if blocked is not None and now < blocked['until'] and (
                blocked['exact'] == wanted
                or (blocked['cpu_at_least'] is not None
                    and target['cpu_millis'] >= blocked['cpu_at_least'])
                or (blocked['memory_at_least'] is not None
                    and target['memory_bytes'] >= blocked['memory_at_least'])):
            return
        patch = {'spec': {'resources': {'requests': {
            'cpu': cpu_quantity(target['cpu_millis']),
            'memory': str(target['memory_bytes']),
        }}}}
        name = pod.get('metadata', {}).get('name')
        result = self.runner.kube(
            ['patch', 'pod', name, '--subresource', 'resize', '--type=merge',
             '-p', json.dumps(patch)], check=False
        )
        if getattr(result, 'returncode', 1) != 0:
            detail = (getattr(result, 'stderr', b'') or b'').decode(errors='replace')[-500:]
            self.resize_blocked[key] = self._refusal(
                detail, wanted, current_cpu, current_memory, now + 300)
            log.warning('Task Pod resize refused for %s: %s' % (name, detail))
            return
        self.resize_blocked.pop(key, None)
        if target['shrank']:
            state['last_shrink_at'] = now
            # The cooldown lives on the Pod it applies to, never in the journal.
            self.runner.kube(['annotate', 'pod', name, '%s=%s' % (LAST_SHRINK, now), '--overwrite'],
                             check=False)
            log.info('Task Pod %s reservation shrank to %sm/%s bytes' % (
                name, target['cpu_millis'], target['memory_bytes']))
        else:
            log.info('Task Pod %s reservation grew to %sm/%s bytes' % (
                name, target['cpu_millis'], target['memory_bytes']))

    @staticmethod
    def _refusal(detail, wanted, current_cpu, current_memory, until):
        """What a refused resize blocks until ``until``.

        A grow above node allocatable (403 "didn't have enough allocatable
        resources") stays refused for every larger target, so block the whole
        range of the grown resource instead of only the exact target; the next
        128 MiB or 50m step would be refused the same way.  Any other refusal
        blocks only the exact target.
        """
        blocked = {'until': until, 'exact': wanted, 'cpu_at_least': None, 'memory_at_least': None}
        if 'allocatable' not in detail.lower():
            return blocked
        blocked['exact'] = None
        if wanted[0] > current_cpu:
            blocked['cpu_at_least'] = wanted[0]
        if wanted[1] > current_memory:
            blocked['memory_at_least'] = wanted[1]
            found = re.search(r'allocatable:\s*([0-9]+)', detail)
            if 'memory' in detail and found and int(found.group(1)) < wanted[1]:
                blocked['memory_at_least'] = int(found.group(1)) + 1
        return blocked

    def recover_commands(self):
        """Restore command watches for the live Pods that have an operation journal here."""
        for pod in self.watch.live_pods():
            binding, _ = self._bound_pod(pod)
            if binding is None or not (self.root / binding['pod_id'] / allocation_key(binding)).is_dir():
                continue
            try:
                self.controller(binding).recover_commands()
            except Exception as exc:
                log.warning('Task Pod command recovery failed: ' + str(exc))

    def _live_items(self):
        if self.watch.complete():
            return {'items': self.watch.live_pods()}
        return self.runner.kube_json(['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json'])

    def start_monitor(self):
        from threading import Thread

        self.watch.start()

        def recover():
            # The bindings come from the live Pods, so wait for the first complete list.
            while not self.watch.complete():
                time.sleep(1)
            self.recover_commands()

        def reservation():
            # Separate from the watch: a slow guard read or resize patch must
            # never delay the observations the server polls every 10 s.
            while True:
                started = time.monotonic()
                try:
                    self.service(self._live_items())
                except Exception as exc:
                    log.warning('Task Pod reservation service failed: ' + str(exc))
                time.sleep(max(0.1, 10 - (time.monotonic() - started)))

        def idle():
            from base_transfer import expire_transfers

            while True:
                try:
                    expire_transfers(self.root / 'base-transfer', time.time() - 3600)
                except OSError as exc:
                    log.warning('Space Base staging cleanup failed: ' + str(exc))
                with self.controllers_lock:
                    controllers = list(self.controllers.values())
                for controller in controllers:
                    if controller.backend.binding['task_id'] is None:
                        continue
                    try:
                        controller.stop_idle()
                    except Exception as exc:
                        log.warning('Task Pod idle check failed: ' + str(exc))
                time.sleep(30)

        def storage():
            # Host statvfs guard calls never delay the observations either.
            while True:
                started = time.monotonic()
                try:
                    self.sample_storage()
                except Exception as exc:
                    log.warning('Task Pod storage sampling failed: ' + str(exc))
                time.sleep(max(0.1, STORAGE_SAMPLE_INTERVAL_SECONDS - (time.monotonic() - started)))

        Thread(target=recover, name='task-pod-recovery', daemon=True).start()
        Thread(target=reservation, name='task-pod-reservation', daemon=True).start()
        Thread(target=storage, name='task-pod-storage', daemon=True).start()
        Thread(target=idle, name='task-pod-idle', daemon=True).start()


def select_image_source(runner, config):
    """Probe a real runtime mount. Kubernetes can accept the API field and omit the volume."""
    requested = config.get('image_source', 'auto')
    if requested == 'nodeCache':
        return requested
    if requested not in ('auto', 'imageVolume'):
        raise ValueError('unknown execution.pods.imageSource')
    from uuid import uuid4

    name = 'aidash-image-probe-' + uuid4().hex[:16]
    static = release(config)[0] == 'rust'
    image = config['helper_image']
    probe = {
        'apiVersion': 'v1',
        'kind': 'Pod',
        'metadata': {'name': name, 'labels': {'aidash-sandbox': 'true'}},
        'spec': {
            'runtimeClassName': config['runtime_class'],
            'restartPolicy': 'Never',
            'automountServiceAccountToken': False,
            'nodeSelector': config.get('node_selector', {}),
            'tolerations': config.get('tolerations', []),
            'volumes': [
                {'name': 'image', 'image': {'reference': image, 'pullPolicy': 'IfNotPresent'}}
            ],
            'containers': [
                {
                    'name': 'probe',
                    'image': image,
                    'command': [IMAGE_BINARY, 'probe', 'image-volume', '/image'] if static else [
                        'python3',
                        '-I',
                        '-c',
                        'from pathlib import Path; exit(0 if any(x.split()[4]=="/image" and "ro" in x.split()[5].split(",") for x in Path("/proc/self/mountinfo").read_text().splitlines()) else 1)',
                    ],
                    'resources': {'limits': {'memory': '128Mi', 'cpu': '100m'}},
                    'securityContext': {
                        'readOnlyRootFilesystem': True,
                        'allowPrivilegeEscalation': False,
                        'capabilities': {'drop': ['ALL']},
                    },
                    'volumeMounts': [{'name': 'image', 'mountPath': '/image', 'readOnly': True}],
                }
            ],
        },
    }
    import time

    result = runner.kube(['create', '-f', '-'], json.dumps(probe).encode(), check=False)
    if result.returncode == 0:
        try:
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                try:
                    phase = (
                        runner.kube_json(['get', 'pod', name, '-o', 'json'])
                        .get('status', {})
                        .get('phase')
                    )
                except (RuntimeError, ValueError, TimeoutError):
                    break
                if phase == 'Succeeded':
                    return 'imageVolume'
                if phase == 'Failed':
                    break
                time.sleep(0.5)
        finally:
            runner.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true'])
    if requested == 'imageVolume':
        raise RuntimeError('Kubernetes ImageVolume probe failed')
    return 'nodeCache'


def guard_on_node(backend, node):
    guard = backend.config.get('node_guard')
    if isinstance(guard, list):
        local = backend.runner.execution_pods.config
        if local.get('cache_node') != node or not local.get('cache_command'):
            raise RuntimeError('no cache command configured for the scheduled node')
        from base_transfer import guard_command
        return guard_command([], local['cache_command'], 'node-cache', backend.environment)[0]
    if not isinstance(guard, dict):
        raise RuntimeError('node-local cache requires the node guard')
    matches = backend.kube_json(
        [
            '--namespace',
            guard['namespace'],
            'get',
            'pods',
            '-l',
            guard['selector'],
            '--field-selector',
            'spec.nodeName=' + node,
            '-o',
            'json',
        ]
    )['items']
    ready = [
        p
        for p in matches
        if p['spec'].get('nodeName') == node
        and not p['metadata'].get('deletionTimestamp')
        and any(
            c.get('type') == 'Ready' and c.get('status') == 'True'
            for c in p['status'].get('conditions', [])
        )
    ]
    if len(ready) != 1:
        raise RuntimeError('exactly one ready node guard required for the Task cache')
    prefix = backend.command + [
        '--namespace',
        guard['namespace'],
        'exec',
        '-i',
        ready[0]['metadata']['name'],
        '-c',
        guard.get('container', 'guard'),
        '--',
    ]
    from base_transfer import guard_command
    return guard_command(prefix, ['python3', '-I', '/opt/aidash/node_cache.py'],
                         'node-cache', backend.environment, ready[0], guard.get('container', 'guard'))[0]


def cache_action(backend, guard, action, request, timeout=45):
    result = subprocess.run(
        guard + [action],
        input=json.dumps(request).encode(),
        env=backend.environment,
        stdout=subprocess.DEVNULL,
        check=False,
        timeout=timeout,
    )
    check_cache_exit(result.returncode)


def check_cache_exit(code):
    from execution_pod import ExecutionPodError

    if code == 75:
        raise ExecutionPodError('node_cache_full', 'node cache full')
    if code:
        raise RuntimeError('node cache guard failed (exit ' + str(code) + ')')


def prepare_node_cache(backend, config, pod_name, settings, check_startup):
    """Complete cache preparation after kubelet pulls the authenticated guest image."""
    import time

    deadline = time.monotonic() + 1800
    next_check = time.monotonic() + 5
    while time.monotonic() < deadline:
        pod = backend.kube_json(['get', 'pod', pod_name, '-o', 'json'])
        if time.monotonic() >= next_check:
            check_startup(pod_name, pod, settings)
            next_check = time.monotonic() + 5
        statuses = pod.get('status', {}).get('containerStatuses', [])
        if any(c['name'] == 'execution' and 'running' in c.get('state', {}) for c in statuses):
            break
        if pod.get('status', {}).get('phase') in ('Failed', 'Succeeded'):
            raise RuntimeError('Task Pod ended before cache preparation')
        time.sleep(0.25)
    else:
        raise TimeoutError('Task Pod did not start its cache reader')
    if not backend.runner.task_pods.observe_uid(settings['placement'], pod['metadata']['uid']):
        from execution_pod import stale_generation

        raise stale_generation(
            'pod_incarnation_changed', 'Kubernetes Pod incarnation changed',
            pod_id=settings['placement']['pod_id'],
            requested_pod_generation=settings['placement']['pod_generation'],
            pod_uid=pod['metadata']['uid'],
        )
    from execution_pod import ExecutionPodError
    try:
        verify_pod(backend.runner, config, pod)
    except (ValueError, KeyError, RuntimeError, subprocess.TimeoutExpired) as error:
        raise ExecutionPodError('admission_unverified', str(error)) from error
    node = pod['spec']['nodeName']
    args = guard_on_node(backend, node)
    binding = settings['placement']
    request = {
        'uid': pod['metadata']['uid'],
        'space': binding['scratch_space_id'],
        'version': binding['base_manifest'],
        'source': config['resolved_image_source'],
        'image': settings['image'],
    }
    for extra in ('patch', 'inherited'):
        if binding.get(extra):
            request[extra + '_version'] = binding[extra]['digest']
    # Mark this Pod's references before allowing a new entry to evict anything.
    cache_action(backend, args, 'pin', request)
    IMAGE_SOURCES[config['resolved_image_source']].prepare(backend, args, request)
    if (
        binding['base_manifest']
        != '44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a'
    ):
        backend.runner.task_pods.materialize(backend, args, request)
    for extra in ('patch', 'inherited'):
        if binding.get(extra):
            backend.runner.task_pods.materialize(backend, args, dict(request, version=binding[extra]['digest']))
    if binding['task_id'] is None:
        return pod
    from execution_pod import base_command

    backend.runner.kube(
        ['exec', pod_name, '-c', 'execution', '--']
        + base_command('claim-task', json.dumps(binding, sort_keys=True))
    )


def _label_selector_matches(selector, labels):
    """Evaluate a Kubernetes LabelSelector (matchLabels / matchExpressions) against node labels."""
    if not selector:
        return True
    if not isinstance(selector, dict):
        return False
    labels = labels or {}
    for key, expected in (selector.get('matchLabels') or {}).items():
        if labels.get(key) != expected:
            return False
    for expr in selector.get('matchExpressions') or []:
        key = expr.get('key')
        operator = expr.get('operator')
        values = expr.get('values') or []
        if operator == 'In':
            if key not in labels or labels[key] not in values:
                return False
        elif operator == 'NotIn':
            if key in labels and labels[key] in values:
                return False
        elif operator == 'Exists':
            if key not in labels:
                return False
        elif operator == 'DoesNotExist':
            if key in labels:
                return False
        else:
            return False
    return True


def _node_selector_terms_match(terms, node_name, node_labels):
    """Evaluate PV nodeAffinity.required.nodeSelectorTerms against a Pod's scheduled node."""
    if not terms:
        return True
    labels = node_labels or {}
    for term in terms:
        if not isinstance(term, dict):
            continue
        ok = True
        for expr in term.get('matchExpressions') or []:
            key = expr.get('key')
            operator = expr.get('operator')
            values = expr.get('values') or []
            if operator == 'In':
                if key not in labels or labels[key] not in values:
                    ok = False
                    break
            elif operator == 'NotIn':
                if key in labels and labels[key] in values:
                    ok = False
                    break
            elif operator == 'Exists':
                if key not in labels:
                    ok = False
                    break
            elif operator == 'DoesNotExist':
                if key in labels:
                    ok = False
                    break
            elif operator in ('Gt', 'Lt') and len(values) == 1:
                try:
                    actual = int(labels[key])
                    bound = int(values[0])
                except (KeyError, ValueError, TypeError):
                    ok = False
                    break
                if (operator == 'Gt' and actual <= bound) or (operator == 'Lt' and actual >= bound):
                    ok = False
                    break
            else:
                ok = False
                break
        if not ok:
            continue
        for field in term.get('matchFields') or []:
            key = field.get('key')
            operator = field.get('operator')
            values = field.get('values') or []
            if key != 'metadata.name' or not node_name:
                ok = False
                break
            if operator == 'In' and node_name not in values:
                ok = False
                break
            if operator == 'NotIn' and node_name in values:
                ok = False
                break
            if operator not in ('In', 'NotIn'):
                ok = False
                break
        if ok:
            return True
    return False


def _pv_inferred_labels(pv, node_name):
    """Infer unambiguous single-value topology labels from a PV's nodeAffinity when Node objects are absent."""
    labels = {}
    if node_name:
        labels['kubernetes.io/hostname'] = node_name
    terms = ((pv.get('spec') or {}).get('nodeAffinity') or {}).get('required', {}).get('nodeSelectorTerms') or []
    if len(terms) == 1 and isinstance(terms[0], dict):
        for expr in terms[0].get('matchExpressions') or []:
            values = expr.get('values') or []
            if expr.get('operator') == 'In' and len(values) == 1 and isinstance(expr.get('key'), str):
                labels[expr['key']] = str(values[0])
    return labels


def pv_pool_id(pv, claim, pod):
    """Derive a deterministic physical storage pool identifier from the bound PV."""
    import hashlib

    spec = (pv or {}).get('spec') or {}
    storage_class = (
        spec.get('storageClassName')
        or ((claim or {}).get('spec') or {}).get('storageClassName')
        or ''
    )
    csi = spec.get('csi') or {}
    driver = csi.get('driver') or ('local' if 'local' in spec else 'hostPath' if 'hostPath' in spec else '')
    attrs = csi.get('volumeAttributes') or {}
    pool_attrs = {
        key: attrs[key]
        for key in sorted(attrs)
        if key in POOL_ATTRIBUTE_KEYS and isinstance(attrs[key], str) and attrs[key]
    }
    terms = ((spec.get('nodeAffinity') or {}).get('required') or {}).get('nodeSelectorTerms') or []
    canonical_terms = []
    scope_parts = []
    for term in terms:
        if not isinstance(term, dict):
            continue
        exprs = []
        for kind in ('matchExpressions', 'matchFields'):
            for expr in term.get(kind) or []:
                key = expr.get('key', '')
                op = expr.get('operator', '')
                vals = tuple(sorted(str(v) for v in (expr.get('values') or ())))
                exprs.append((kind, key, op, vals))
                if op == 'In' and len(vals) == 1:
                    scope_parts.append(f'{key}={vals[0]}')
        if exprs:
            canonical_terms.append(tuple(sorted(exprs)))
    canonical_terms.sort()
    if not canonical_terms and driver in LOCAL_STORAGE_DRIVERS:
        node_name = ((pod or {}).get('spec') or {}).get('nodeName')
        if node_name:
            canonical_terms.append((('node', 'kubernetes.io/hostname', 'In', (node_name,)),))
            scope_parts.append(f'node={node_name}')
    descriptor = {
        'storage_class': storage_class,
        'driver': driver,
        'attributes': pool_attrs,
        'topology': canonical_terms,
    }
    digest = hashlib.sha256(json.dumps(descriptor, sort_keys=True, separators=(',', ':')).encode()).hexdigest()[:16]
    scope = ','.join(sorted(set(scope_parts))) if scope_parts else 'cluster'
    if len(scope) > 48:
        scope = scope[:48]
    return f'{storage_class}:{driver}:{scope}:{digest}'


def pool_free_bytes(pv, claim, pod, csi_listing, storage_class, *, nodes_by_name=None):
    """Return the CSIStorageCapacity free bytes for the bound PV's physical pool only."""
    from execution_pod import quantity_bytes

    if not isinstance(csi_listing, dict):
        return None
    spec = (pv or {}).get('spec') or {}
    effective_class = (
        spec.get('storageClassName')
        or ((claim or {}).get('spec') or {}).get('storageClassName')
        or storage_class
    )
    if not effective_class:
        return None
    node_name = ((pod or {}).get('spec') or {}).get('nodeName')
    pv_terms = ((spec.get('nodeAffinity') or {}).get('required') or {}).get('nodeSelectorTerms') or []
    driver = ((spec.get('csi') or {}).get('driver')
              or ('local' if 'local' in spec else 'hostPath' if 'hostPath' in spec else ''))
    local_driver = driver in LOCAL_STORAGE_DRIVERS
    if nodes_by_name is not None and node_name in nodes_by_name:
        node_labels = nodes_by_name[node_name]
    else:
        node_labels = _pv_inferred_labels(pv, node_name)
    if pv_terms and not _node_selector_terms_match(pv_terms, node_name, node_labels):
        return None
    matches = []
    for item in csi_listing.get('items', ()):
        if not isinstance(item, dict) or item.get('storageClassName') != effective_class:
            continue
        selector = item.get('nodeTopology') or {}
        has_selector = bool(selector.get('matchLabels') or selector.get('matchExpressions'))
        if (pv_terms or local_driver) and not has_selector:
            continue
        if has_selector and not _label_selector_matches(selector, node_labels):
            continue
        if local_driver and nodes_by_name and len(nodes_by_name) > 1:
            matched_nodes = [
                name for name, labels in nodes_by_name.items()
                if _label_selector_matches(selector, labels)
            ]
            if matched_nodes != [node_name]:
                continue
        raw_capacity = item.get('capacity')
        if raw_capacity is None:
            return None
        try:
            matches.append(int(quantity_bytes(raw_capacity)))
        except (ValueError, TypeError):
            return None
    if len(matches) != 1:
        return None
    return matches[0]
