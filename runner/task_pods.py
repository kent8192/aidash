"""Placement for the server-owned, version 3 Task Pod protocol."""

from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from uuid import UUID

from helper_protocol import (BINARY, IMAGE_BINARY, LEGACY_HELPER_PROTOCOL, execution_container,
                             protocol_supported, release, rust_pod, verify_pod)
from runner_log import get_logger

log = get_logger('task_pods')

STORAGE_SAMPLE_INTERVAL_SECONDS = 10
STORAGE_SAMPLE_TTL_SECONDS = 30
LOCAL_STORAGE_DRIVERS = frozenset(('topolvm.io', 'local.csi.openebs.io', 'local', 'hostPath'))
POOL_ATTRIBUTE_KEYS = frozenset((
    'topolvm.io/device-class', 'device-class', 'pool', 'poolName', 'vgName', 'storagePool',
))


ADOPT_PLACEMENT = (
    '/v2/pods/ensure',
    '/v2/pods/delete',
    '/v2/runs/stop',
    '/v2/runs/stop_sessions',
    '/v2/layer/checkpoint',
    '/v2/layer/quiesce',
)
# An ended handed-over Layer is pruned, or its replaced Pods searched, before
# any adopting request reaches it. These routes accept the server-confirmed
# successor without adopting the placement (#1710).
OWNER_CONFIRMED_ENDED = (
    '/v2/layer/prune-chunk',
    '/v2/layer/prune',
    '/v2/layer/prior',
)


def confirms_layer_owner(owner, binding, deadline):
    # ADR 0194 allows the server to move this Layer to a successor Task.
    # Its directory checked the new owner in the same lookup as the lease.
    return owner == {
        'fence': {k: binding[k] for k in ('pod_id', 'pod_generation', 'task_id', 'task_generation')},
        'layer_id': binding['layer_id'],
        'scratch_space_id': binding['scratch_space_id'],
        'expires_at': deadline,
    }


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
    claim['metadata']['labels'] = {
        'aidash.run/task-layer': binding['layer_id'],
        'aidash.run/scratch-space': binding['scratch_space_id'],
    }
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


def observe_uid(folder, uid):
    """Bind a server generation to the first observed Kubernetes Pod incarnation."""
    import os
    from runner_journal import sync_directory

    if not isinstance(uid, str) or not uid:
        return False
    marker = folder / 'incarnation'
    if not marker.exists():
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=folder) as pending:
            pending.write(uid.encode())
            pending.flush()
            os.fsync(pending.fileno())
            try:
                os.link(pending.name, marker)
                sync_directory(folder)
            except FileExistsError:
                pass
    return marker.read_text() == uid


def retirement(journal, generation, *, for_stop=False):
    """The kubelet's cause takes precedence over a server-side lease fence."""
    for name in ('evicted.json', 'retire.json'):
        try:
            record = json.loads((journal / name).read_bytes())
        except FileNotFoundError:
            continue
        if for_stop and (record['generation'] != generation
                         or record['uid'] != (journal / 'incarnation').read_text()):
            from execution_pod import ExecutionPodError

            raise ExecutionPodError('termination_unconfirmed', 'Retirement evidence belongs to another Pod')
        if record['generation'] == generation:
            return record
    return None


class TaskBackend:
    """Bind all exec transports, including streamed operations, to the accepted generations."""

    def __init__(self, runner, binding, root):
        self.runner, self.binding, self.root = runner, binding, root
        self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.command = runner.command
        self.environment = runner.environment

    def stop_target(self):
        return retirement(self.root, self.binding['pod_generation'], for_stop=True)

    def mark_stopped(self, reason):
        from runner_journal import save

        save(self.root / 'stopped.json', {'reason': reason})

    def __getattr__(self, name):
        return getattr(self.runner, name)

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


class TaskPods:
    def __init__(self, runner):
        import threading

        self.runner = runner
        self.root = runner.root / 'task-pods'
        self.root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.locks = defaultdict(threading.RLock)
        self.controllers = {}
        # The reservation, idle and request threads all touch the controller table.
        self.controllers_lock = threading.RLock()
        self.pool_workers = set()
        self.deadlines = {}
        self.lease_locks = defaultdict(threading.Lock)
        # Reservation samples and shrink state live per Pod incarnation; the
        # restart path rebuilds samples from the next guard reading.
        self.reservation_samples = {}
        self.reservation_state = {}
        self.reservation_uids = {}
        self.orphan_seen = {}
        self.unready_seen = {}
        self.orphans_deleted = 0
        self.resize_blocked = {}
        self.infeasible_seen = set()
        self.storage_samples = {}
        self.storage_lock = threading.Lock()
        # Keep helper manifest verification off the lease-renewal thread and key
        # cached results to the exact Pod incarnation and helper release.
        self.helper_verify_lock = threading.Lock()
        self.helper_verifications = {}
        self.helper_verify_futures = {}
        self.helper_verify_pool = ThreadPoolExecutor(max_workers=4, thread_name_prefix='helper-verify')
        self.helper_verify_timeout = 10

    def confirm(self, key, deadline):
        from execution_pod import stale_generation

        now = time.time()
        if type(deadline) is not int or deadline <= now or deadline > now + 31:
            raise stale_generation(
                'lease_expired', 'Task Pod lease has expired',
                pod_id=key[0], requested_pod_generation=key[1],
                lease_expires_at=deadline if type(deadline) is int else None,
                lease_expires_at_type=None if type(deadline) is int else type(deadline).__name__,
                now=int(now), max_lease_seconds=31,
            )
        with self.lease_locks[key[0]]:
            self.deadlines[key] = max(self.deadlines.get(key, 0), deadline)

    def confirm_base(self, key, update):
        """Mirror a committed server decision only for its observed incarnation."""
        from runner_journal import save

        pod, generation = key
        folder = self.root / pod
        with self.lease_locks[pod]:
            try:
                binding = json.loads((folder / 'placement.json').read_bytes())
                if binding['pod_id'] != pod or binding['pod_generation'] != generation:
                    return
                journal = folder / allocation_key(binding)
                uid = (journal / 'incarnation').read_text()
            except FileNotFoundError:
                return
            if uid != update['pod_uid'] or retirement(journal, generation):
                return
            path = journal / 'base-update.json'
            previous = json.loads(path.read_bytes()) if path.exists() else {}
            if previous.get('pod_uid') == uid and previous['update_deadline'] < update['update_deadline']:
                update = dict(update, update_deadline=previous['update_deadline'],
                              first_update_detected_at=previous['first_update_detected_at'])
            if previous != update:
                save(path, update)
            if update['replace'] or time.time() >= update['update_deadline']:
                save(journal / 'retire.json', dict(uid=uid, generation=generation, reason='pod_updated'))

    def retire(self, pod, generation):
        """Journal a server fence without blocking lease confirmations on stop."""
        from runner_journal import save

        if type(generation) is not int or generation < 1:
            raise ValueError('invalid retirement generation')
        folder = self.root / pod
        with self.lease_locks[pod]:
            try:
                binding = json.loads((folder / 'placement.json').read_bytes())
                if binding['pod_id'] != pod or binding['pod_generation'] != generation:
                    return
                journal = folder / allocation_key(binding)
                uid = (journal / 'incarnation').read_text()
            except FileNotFoundError:
                # A newer placement may already have replaced the marker.
                return
            if not retirement(journal, generation):
                save(journal / 'retire.json', {'uid': uid, 'generation': generation, 'reason': 'pod_lost'})
            self.deadlines.pop((pod, generation), None)
        with self.storage_lock:
            self.storage_samples.pop((pod, generation), None)

    def prior_archive(self, binding, body):
        """Inspect or read a replaced Pod's Runner archive of the same Task Layer (#1710).

        The replaced Pod's folder stays read-only: no marker, lease or Pod
        changes, and a retirement tombstone does not hide its archives. A
        folder that is gone is a confirmed absence; a marker naming another
        Layer is a typed refusal.
        """
        from execution_pod import stale_generation
        from layer_checkpoint import inspect_archive_state, read_archive_chunk

        if set(body) - {'placement', 'lease_expires_at', 'scratch_space_id', 'action',
                        'pod_id', 'pod_generation', 'stint_id', 'offset', 'limit', 'marker'}:
            raise ValueError('unexpected prior archive field')
        prior = str(UUID(body['pod_id']))
        if prior == binding['pod_id']:
            raise ValueError('prior archive must name a replaced Pod')
        generation = body['pod_generation']
        if type(generation) is not int or generation < 1:
            raise ValueError('invalid prior Pod generation')
        stint = str(UUID(body['stint_id']))
        action = body.get('action')
        if action not in ('inspect', 'read'):
            raise ValueError('invalid prior archive action')
        folder = self.root / prior
        try:
            info = folder.lstat()
        except FileNotFoundError:
            if action == 'read':
                raise ValueError('prior Pod archive is gone') from None
            return {'pod': 'absent', 'data': None, 'marker': None, 'verified': False}
        if not stat.S_ISDIR(info.st_mode):
            raise ValueError('invalid prior Pod folder')
        marker = folder / 'placement.json'
        if marker.is_file():
            recorded = json.loads(marker.read_bytes())
            if (recorded.get('layer_id') != binding['layer_id']
                    or recorded.get('scratch_space_id') != binding['scratch_space_id']
                    or type(recorded.get('pod_generation')) is not int
                    or recorded['pod_generation'] < generation):
                raise stale_generation(
                    'prior_pod_mismatch', 'The replaced Pod does not hold this Task Layer',
                    pod_id=prior, requested_pod_generation=generation,
                    recorded_pod_generation=recorded.get('pod_generation'),
                    same_layer=recorded.get('layer_id') == binding['layer_id'],
                )
        directory = folder / 'checkpoints'
        if action == 'read':
            if type(body.get('marker')) is not bool:
                raise ValueError('invalid checkpoint marker flag')
            target = directory / (stint + ('.json' if body['marker'] else '.tar'))
            return {'data': read_archive_chunk(target, body.get('offset'), body.get('limit', 1 << 20))}
        state = inspect_archive_state(directory, binding['layer_id'], stint)
        reply = {'pod': 'present', 'data': state['data'], 'marker': state['marker'],
                 'verified': state['verified']}
        if state['verified'] and state['versions'] is not None:
            reply['versions'] = state['versions']
        return reply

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
        from execution_pod import ExecutionPodController

        for marker in sorted(self.root.glob('*/placement.json')):
            try:
                binding = json.loads(marker.read_bytes())
            except FileNotFoundError:
                continue
            key = allocation_key(binding)
            with self.controllers_lock:
                controller = self.controllers.get(key)
            if controller is None:
                root = marker.parent / key
                if not root.is_dir():
                    continue
                backend = TaskBackend(self.runner, binding, root)
                controller = ExecutionPodController(backend, self.runner.execution_pods.config)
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
        total['orphans_deleted'] = self.orphans_deleted
        return total

    def request(self, task, path, body, dispatch):
        from execution_pod import stale_generation
        from layer_checkpoint import reclaim_waiting_release
        from runner_journal import save

        binding = placement(body['placement'], task)
        # Keep this authenticated server assertion out of the placement marker
        # and never pass it on to an execution container.
        owner = None
        if 'confirmed_layer_owner' in body:
            body = body.copy()
            owner = body.pop('confirmed_layer_owner')
        inspection = path == '/v2/layer/checkpoint' and body.get('inspect_only') is True
        logical = binding['scratch_space_id']
        if body.get('scratch_space_id', logical) != logical:
            raise ValueError('Scratch Space differs from Task placement')
        pod = binding['pod_id']
        with self.locks[pod]:
            marker = self.root / pod / 'placement.json'
            previous = json.loads(marker.read_bytes()) if marker.exists() else None
            tombstone = marker.parent / 'retired.json'
            retired = json.loads(tombstone.read_bytes()) if tombstone.exists() else None
            if retired is not None and retired >= binding['pod_generation']:
                raise stale_generation(
                    'placement_retired', 'Task Pod placement retired',
                    pod_id=pod, requested_pod_generation=binding['pod_generation'],
                    retired_pod_generation=retired,
                )
            key = (pod, binding['pod_generation'])
            # claim-task and fenced-exec must keep using the exact placement
            # linked inside this Pod. Journal storage separately per generation.
            expansion = None
            if previous and 'capacity' in previous and 'capacity' in binding:
                requested = binding['capacity']['storage_bytes']
                capacity = dict(previous['capacity'], storage_bytes=requested)
                if binding == dict(previous, capacity=capacity):
                    record = marker.parent / allocation_key(binding) / 'storage.json'
                    current = (json.loads(record.read_bytes()) if record.exists()
                               else previous['capacity']['storage_bytes'])
                    if requested < current or (requested > current and path != '/v2/pods/ensure'):
                        raise stale_generation(
                            'placement_storage_changed', 'Task Pod storage reservation has changed',
                            **fence_detail(binding, previous),
                        )
                    if (path == '/v2/pods/ensure' and 'capacity_bytes' in body
                            and body['capacity_bytes'] != requested):
                        raise ValueError('Task Layer expansion differs from reservation')
                    if requested > current:
                        if 'capacity_bytes' not in body:
                            raise ValueError('Task Layer expansion requires a size')
                        expansion = (record, requested)
                    binding = previous
                    body = dict(body, placement=previous)
            if previous and previous != binding:
                same_layer = (
                    previous['layer_id'] == binding['layer_id']
                    and previous['scratch_space_id'] == logical
                    and previous['pod_id'] == pod
                    and (
                        previous['task_id'] in (None, task)
                        or (
                            (path in ADOPT_PLACEMENT or path in OWNER_CONFIRMED_ENDED)
                            and ('inspect_only' not in body or inspection)
                            and confirms_layer_owner(owner, binding, body.get('lease_expires_at'))
                        )
                    )
                )
                next_generation = binding['pod_generation'] > previous[
                    'pod_generation'
                ] and binding['task_generation'] > (previous['task_generation'] or 0)
                pool_claim = previous['task_id'] is None and pod_identity(previous) == pod_identity(
                    binding
                )
                if not same_layer or not (next_generation or pool_claim):
                    refuse_stale(
                        path, pod, previous, binding,
                        'the marker is another Layer or the request is not a newer generation',
                    )
                    raise stale_generation(
                        'placement_not_successor', 'Task Pod placement has changed',
                        **fence_detail(binding, previous),
                        same_layer=same_layer, next_generation=next_generation, pool_claim=pool_claim,
                    )
            if path == '/v2/layer/prior':
                # Like inspect_only, reading a replaced Pod's archives never adopts a placement.
                self.confirm(key, body['lease_expires_at'])
                return self.prior_archive(binding, body)
            if path == '/v2/layer/checkpoint' and 'inspect_only' in body and type(body['inspect_only']) is not bool:
                raise ValueError('invalid inspect_only flag')
            # An ended Task must inspect before capture, even when its successor
            # never ran. Keep the marker and the old writer intact for adoption.
            if inspection:
                import layer_checkpoint

                if body.get('snapshot') is True:
                    raise ValueError('inspect_only cannot be combined with snapshot')
                # Runners predating the inventory protocol treat this as a write.
                if not callable(getattr(layer_checkpoint, 'inspect_archive_state', None)):
                    raise ValueError('checkpoint inspection is unavailable')
                self.confirm(key, body['lease_expires_at'])
                return dispatch(
                    self.controller(binding), path, dict(body, scratch_space_id=allocation_key(binding)),
                )
            if path == '/v2/layer/checkpoint' and previous is None and body.get('snapshot') is not True:
                self.confirm(key, body['lease_expires_at'])
                controller = self.controller(binding)
                stint = str(UUID(body['stint_id']))
                checkpoints = marker.parent / 'checkpoints'
                has_files = (checkpoints / (stint + '.tar')).exists() or (checkpoints / (stint + '.json')).exists()
                if not has_files and controller._get('pvc', controller.config['claim_name']) is None:
                    # The Stint can end before the first Pod ensure. Without a
                    # mounted Layer or an existing claim, there are no bytes to upload.
                    return {'local': False}
            if path == '/v2/layer/prune-chunk':
                from base_transfer import receive

                self.confirm(key, body['lease_expires_at'])
                return receive(self.staging(binding), path, body)
            if path in ('/v2/files/usage', '/v2/layer/prune'):
                from control import scratch_resource_name
                if path == '/v2/layer/prune':
                    if 'confirm_missing' in body and type(body['confirm_missing']) is not bool:
                        raise ValueError('invalid confirm_missing flag')
                    if body.get('confirm_missing') is True:
                        if 'digest' in body or set(body) - {'placement', 'lease_expires_at', 'confirm_missing', 'scratch_space_id'}:
                            raise ValueError('confirm_missing must only include placement and confirm_missing')
                controller = self.controller(binding)
                allocation = allocation_key(binding)
                if not controller._get('pod', scratch_resource_name(allocation)):
                    expected_names = [scratch_resource_name(allocation)]
                    if path == '/v2/layer/prune' and previous and previous != binding:
                        prev_name = scratch_resource_name(allocation_key(previous))
                        expected_names.append(prev_name)
                        if controller._get('pod', prev_name):
                            raise ValueError('Task Layer still has an execution writer')
                    self.confirm(key, body['lease_expires_at'])
                    route = '/v2/layer/usage' if path == '/v2/files/usage' else path
                    local = dict(body, scratch_space_id=allocation)
                    if path == '/v2/layer/prune':
                        local['_has_placement_marker'] = previous is not None
                        if body.get('confirm_missing') is True:
                            local['_expected_pod_names'] = expected_names
                    return dispatch(controller, route, local)
                if path == '/v2/layer/prune':
                    raise ValueError('Task Pod must stop before pruning')
            receipt = None
            if (
                path in ('/v2/files/clear-status', '/v2/files/clear-thread')
                and 'wipe_ticket' in body
            ):
                ticket = body['wipe_ticket']
                if not isinstance(ticket, str) or not ticket.isascii() or not ticket.isdigit():
                    raise ValueError('invalid Thread wipe ticket')
                receipt = marker.parent / 'thread-clears' / str(UUID(body['thread_id']))
            if path in ('/v2/layer/read', '/v2/layer/manifest', '/v2/layer/release', '/v2/files/clear-status'):
                # These durable receipts and archives can be read with the Task stopped.
                self.confirm(key, body['lease_expires_at'])
                if path == '/v2/files/clear-status':
                    if receipt is None:
                        raise ValueError('Thread wipe ticket required')
                    return receipt.is_file() and json.loads(receipt.read_bytes()) == ticket
                return dispatch(
                    self.controller(binding),
                    path,
                    dict(body, scratch_space_id=allocation_key(binding)),
                )
            claim = (
                previous
                and previous.get('task_id') is None
                and pod_identity(previous) == pod_identity(binding)
                and path == '/v2/pods/ensure'
            )
            if previous != binding:
                if not claim and path not in ADOPT_PLACEMENT:
                    refuse_stale(
                        path, pod, previous, binding,
                        'the route may not adopt a newer placement',
                    )
                    raise stale_generation(
                        'placement_changed', 'Task Pod placement has changed',
                        **fence_detail(binding, previous), path=path,
                    )
                self.confirm(key, body['lease_expires_at'])
                if previous and not claim:
                    if not (marker.parent / allocation_key(previous) / 'stopped.json').exists():
                        self.controller(previous).stop(allocation_key(previous), reason='pod_lost')
                    self.forget(previous)
                    # The fence above now refuses every request at the older
                    # placement, so nothing can read or release its archive.
                    reclaim_waiting_release(marker.parent, previous)
                marker.parent.mkdir(exist_ok=True, mode=0o700)
                save(marker, binding)
            else:
                self.confirm(key, body['lease_expires_at'])
            controller = self.controller(binding)
            if path == '/v2/pods/ensure' and any(
                (controller.backend.root / file).exists() for file in ('stopped.json', 'evicted.json', 'retire.json')
            ):
                raise stale_generation(
                    'stopped_pod_needs_new_generation', 'Stopped Task Pod requires a new generation',
                    **fence_detail(binding, previous),
                )
            if expansion:
                # The server has committed the reservation. A failed resize
                # can retry ensure at that size, including after a restart.
                save(*expansion)
            elif path == '/v2/pods/ensure' and 'capacity_bytes' in body:
                storage_record = marker.parent / allocation_key(binding) / 'storage.json'
                if storage_record.exists():
                    committed = json.loads(storage_record.read_bytes())
                    if body['capacity_bytes'] < committed:
                        raise stale_generation(
                            'placement_storage_changed', 'Task Pod storage reservation has changed',
                            **fence_detail(binding, previous),
                            requested_storage_bytes=body['capacity_bytes'],
                            current_storage_bytes=committed,
                        )
            local = dict(body, scratch_space_id=allocation_key(binding))
            local.pop('lease_expires_at')
            if path != '/v2/pods/ensure':
                local.pop('placement')
            if path == '/v2/files/clear-thread':
                settings = local['settings']
                if settings['scratch_space_id'] != logical:
                    raise ValueError('thread cleanup Space mismatch')
                local['settings'] = dict(
                    settings, placement=binding, scratch_space_id=allocation_key(binding)
                )
            result = dispatch(controller, path, local)
            if path == '/v2/pods/delete' and isinstance(result, dict) and result.get('deleted') is True:
                # An unconfirmed purge raises and keeps the archive for the
                # server's retry with this placement.
                reclaim_waiting_release(marker.parent, binding)
            if receipt and result.get('cleared') is True:
                receipt.parent.mkdir(mode=0o700, exist_ok=True)
                save(receipt, ticket)
            if isinstance(result, dict):
                result = dict(result)
                if result.get('scratch_space_id') == allocation_key(binding):
                    result['scratch_space_id'] = logical
                if path == '/v2/pods/ensure':
                    result['protocol'] = 'aidash-runner/3'
            return result

    def pool(self, body):
        """Submit idempotent pool work; lease observations continue during image pulling."""
        from execution_pod import stale_generation
        from runner_journal import save
        from task_layer import EMPTY_MANIFEST
        import threading

        pod = str(UUID(body['pod_id']))
        space = str(UUID(body['scratch_space_id']))
        generation = body['generation']
        if (
            type(generation) is not int
            or generation <= 0
            or body['action'] not in ('warm', 'retire')
        ):
            raise ValueError('invalid pool request')
        binding = dict(
            pod_id=pod,
            layer_id=pod,
            scratch_space_id=space,
            pod_generation=generation,
            task_id=None,
            task_generation=None,
            base_manifest=EMPTY_MANIFEST,
            manifest_bytes=2,
        )
        settings = dict(
            body.get('settings') or {}, placement=binding, scratch_space_id=allocation_key(binding)
        )
        marker = self.root / pod / 'placement.json'
        lock = self.locks[pod]
        job = (pod, generation, body['action'])
        with lock:
            previous = json.loads(marker.read_bytes()) if marker.is_file() else None
            if previous and (
                previous['task_id']
                or previous['scratch_space_id'] != space
                or previous['pod_generation'] > generation
            ):
                raise stale_generation(
                    'pool_allocation_changed', 'pool allocation changed',
                    pod_id=pod, requested_pod_generation=generation,
                    current_pod_generation=previous['pod_generation'],
                    current_task_id=previous['task_id'],
                    scratch_space_matches=previous['scratch_space_id'] == space,
                )
            tombstone = marker.parent / 'retired.json'
            last = json.loads(tombstone.read_bytes()) if tombstone.exists() else 0
            if body['action'] == 'retire':
                # Only a completed delete records this generation. Its original
                # termination evidence may already have been collected.
                if last == generation:
                    return {'retired': True}
                if previous:
                    self.controller(previous).delete(allocation_key(previous))
                    self.forget(previous)
                marker.parent.mkdir(mode=0o700, exist_ok=True)
                save(tombstone, max(last, generation))
                return {'retired': True}
            if last >= generation:
                raise stale_generation(
                    'pool_allocation_retired', 'pool allocation retired',
                    pod_id=pod, requested_pod_generation=generation,
                    retired_pod_generation=last,
                )
            if job in self.pool_workers:
                return {'accepted': True}
            self.pool_workers.add(job)

        def prepare():
            try:
                with lock:
                    current = json.loads(marker.read_bytes()) if marker.is_file() else None
                    if current and current != previous:
                        return
                    if tombstone.exists() and json.loads(tombstone.read_bytes()) >= generation:
                        return
                    if previous and previous != binding:
                        self.controller(previous).stop(allocation_key(previous))
                    marker.parent.mkdir(mode=0o700, exist_ok=True)
                    save(marker, binding)
                    self.controller(binding).ensure(settings)
            except Exception as error:
                log.warning('Task Pod pool preparation failed: ' + str(error))
            finally:
                with lock:
                    self.pool_workers.discard(job)

        threading.Thread(target=prepare, daemon=True, name='task-pod-pool').start()
        return {'accepted': True}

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

    @staticmethod
    def _pod_claim_name(pod):
        for volume in (pod.get('spec') or {}).get('volumes') or []:
            if volume.get('name') == 'scratch':
                return (volume.get('persistentVolumeClaim') or {}).get('claimName')
        return None

    def _verify_live_pod_and_claim(self, pod, binding, *, claim=None, pv=None, now=None):
        """Verify live Pod UID, placement, lease, mounted scratch claim, and bound PV."""
        from execution_pod import quantity_bytes

        current = time.time() if now is None else now
        meta = pod.get('metadata') or {}
        uid = meta.get('uid')
        if not uid or meta.get('deletionTimestamp'):
            return None
        status = pod.get('status') or {}
        if status.get('phase') != 'Running':
            return None
        pod_id, generation, layer_id = binding['pod_id'], binding['pod_generation'], binding['layer_id']
        if not self._has_live_lease(pod_id, generation, current):
            return None
        journal = self.root / pod_id / allocation_key(binding)
        if any((journal / name).exists() for name in ('stopped.json', 'evicted.json', 'retire.json')):
            return None
        if retirement(journal, generation) is not None or not observe_uid(journal, uid):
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
            'journal': journal,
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
        """Sample host statvfs usage via node_guard every 10s, separate from lease renewal."""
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
            marker = self.root / sample['pod_id'] / 'placement.json'
            try:
                binding = json.loads(marker.read_bytes())
            except (OSError, ValueError, TypeError):
                continue
            if (binding.get('pod_id'), binding.get('pod_generation'), binding.get('layer_id')) != (
                sample['pod_id'], sample['generation'], sample['layer_id']
            ):
                continue
            pod = pods_by_name.get(scratch_resource_name(allocation_key(binding)))
            if pod is None:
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
        """Idempotently expand a live Task Layer PVC under same-generation fence protection."""
        from control import scratch_resource_name
        from execution_pod import (
            ExecutionPodController, ExecutionPodError, quantity_bytes, stale_generation,
            unprovisionable, volume_refusal,
        )
        from runner_journal import save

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

        now = time.time()
        with self.locks[pod_id]:
            marker = self.root / pod_id / 'placement.json'
            tombstone = marker.parent / 'retired.json'
            retired = json.loads(tombstone.read_bytes()) if tombstone.exists() else None
            if retired is not None and retired >= generation:
                raise stale_generation(
                    'placement_retired', 'Task Pod placement retired',
                    pod_id=pod_id, requested_pod_generation=generation,
                    retired_pod_generation=retired,
                )
            previous = json.loads(marker.read_bytes()) if marker.exists() else None
            if previous is None:
                raise stale_generation(
                    'placement_missing', 'Task Pod placement does not exist',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            if previous['pod_generation'] != generation or previous['layer_id'] != layer_id:
                raise stale_generation(
                    'placement_changed', 'Task Pod placement has changed',
                    pod_id=pod_id,
                    requested_pod_generation=generation,
                    current_pod_generation=previous['pod_generation'],
                    layer_id=layer_id,
                    current_layer_id=previous['layer_id'],
                )
            journal = marker.parent / allocation_key(previous)
            if (any((journal / name).exists() for name in ('stopped.json', 'evicted.json', 'retire.json'))
                    or retirement(journal, generation) is not None):
                raise stale_generation(
                    'pod_ended', 'Task Pod is stopped or retired',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            if not self._has_live_lease(pod_id, generation, now):
                raise stale_generation(
                    'lease_expired', 'Task Pod lease has expired',
                    pod_id=pod_id, requested_pod_generation=generation, now=int(now),
                )
            controller = self.controller(previous)
            pod_name = scratch_resource_name(allocation_key(previous))
            pod = controller._get('pod', pod_name)
            if (not pod or pod.get('metadata', {}).get('deletionTimestamp')
                    or (pod.get('status') or {}).get('phase') != 'Running'
                    or not observe_uid(journal, (pod.get('metadata') or {}).get('uid'))):
                raise stale_generation(
                    'pod_unavailable', 'Live Task Pod is unavailable for expansion',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
            identity = self._placement_identity(pod)
            expected_claim = 'task-layer-' + layer_id
            if (identity is None or pod_identity(identity) != pod_identity(previous)
                    or self._pod_claim_name(pod) != expected_claim):
                raise stale_generation(
                    'placement_changed', 'Live Pod placement does not match Task Layer',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                )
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
            storage_path = journal / 'storage.json'
            had_storage_record = storage_path.exists()
            prior_recorded = json.loads(storage_path.read_bytes()) if had_storage_record else None
            effective_recorded = prior_recorded if had_storage_record else (previous.get('capacity') or {}).get('storage_bytes')
            if ((effective_recorded is not None and target_bytes < effective_recorded)
                    or target_bytes < spec_bytes):
                raise stale_generation(
                    'placement_storage_changed', 'Task Layer expansion cannot shrink or trail current reservation',
                    pod_id=pod_id, requested_pod_generation=generation, layer_id=layer_id,
                    target_bytes=target_bytes,
                    current_storage_bytes=max(effective_recorded or 0, spec_bytes),
                )
            journal.mkdir(mode=0o700, parents=True, exist_ok=True)
            if spec_bytes >= target_bytes:
                if not had_storage_record or prior_recorded != target_bytes:
                    save(storage_path, target_bytes)
                return {
                    'pod_id': pod_id,
                    'generation': generation,
                    'layer_id': layer_id,
                    'claim_uid': claim_uid,
                    'pool_id': pool_id,
                    'target_bytes': target_bytes,
                    'requested_bytes': spec_bytes,
                    'provisioned_bytes': status_bytes,
                }
            # Persist the server-committed reservation before patching the PVC so a
            # crash or lost API reply reconciles the same target on retry.
            unresolved = had_storage_record and prior_recorded == target_bytes
            save(storage_path, target_bytes)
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
                if not unresolved and ExecutionPodController._delete_refused(error):
                    if had_storage_record:
                        save(storage_path, prior_recorded)
                    else:
                        storage_path.unlink(missing_ok=True)
                    # Return a confirmed, unallocated refusal to the reservation
                    # owner. Never give this receipt for an ambiguous prior PATCH.
                    if unprovisionable(str(error)):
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
                actual_requested = int(quantity_bytes(updated['spec']['resources']['requests']['storage']))
                actual_provisioned = int(quantity_bytes(
                    ((updated.get('status') or {}).get('capacity') or {}).get('storage', status_bytes)
                ))
            else:
                actual_requested = target_bytes
                actual_provisioned = status_bytes
            return {
                'pod_id': pod_id,
                'generation': generation,
                'layer_id': layer_id,
                'claim_uid': claim_uid,
                'pool_id': pool_id,
                'target_bytes': target_bytes,
                'requested_bytes': actual_requested,
                'provisioned_bytes': actual_provisioned,
            }

    def space_staging(self, space):
        return self.root / 'base-transfer' / space

    def staging(self, binding):
        return self.space_staging(binding['scratch_space_id'])

    def materialize(self, backend, guard, request):
        from base_transfer import materialize

        materialize(backend, guard, request, self.staging(backend.binding))

    @staticmethod
    def _placement_identity(pod):
        """Parse the immutable placement annotation without trusting path components."""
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
        """The local binding for a live Pod, when its marker still names this incarnation."""
        from control import scratch_resource_name

        identity = self._placement_identity(pod)
        if identity is None or pod['metadata'].get('name') != scratch_resource_name(allocation_key(identity)):
            return None, None
        marker = self.root / identity['pod_id'] / 'placement.json'
        try:
            binding = json.loads(marker.read_bytes())
            if pod_identity(binding) != pod_identity(identity):
                return None, None
        except (OSError, ValueError, KeyError, TypeError):
            return None, None
        return binding, marker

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

    @staticmethod
    def _eviction_reason(pod):
        status = pod.get('status', {}) or {}
        evicted = status.get('reason') == 'Evicted'
        for key in ('initContainerStatuses', 'containerStatuses'):
            for container in status.get(key) or []:
                terminated = (container.get('state') or {}).get('terminated') or {}
                reason = terminated.get('reason')
                if reason == 'OOMKilled' and container.get('name') == 'execution':
                    return 'pod_oom'
                if reason in ('OOMKilled', 'Evicted'):
                    evicted = True
        return 'pod_evicted' if evicted else None

    def _observe_eviction(self, journal, binding, pod):
        """Persist terminal evidence before Kubernetes can remove the Pod."""
        from execution_pod import ExecutionPodController
        from runner_journal import save

        reason = self._eviction_reason(pod)
        path = journal / 'evicted.json'
        fence = journal / 'retire.json'
        if not reason and not path.exists() and not fence.exists():
            return False
        uid = pod['metadata'].get('uid')
        status = pod.get('status') or {}
        unstarted = ExecutionPodController.before_admission(status, allow_evicted=True)
        with self.lease_locks[binding['pod_id']]:
            evicted = path.exists()
            record = retirement(journal, binding['pod_generation']) or {}
            if reason and not evicted and observe_uid(journal, uid):
                # The kubelet cause can supersede a lease fence, but never its dispute.
                terminal = status.get('phase') == 'Failed' and status.get('reason') == 'Evicted'
                disputed = record.get('eviction_disputed', False) or not unstarted
                save(path, {'uid': uid, 'generation': binding['pod_generation'], 'reason': reason,
                            'evicted_before_admission': terminal and not disputed, 'eviction_disputed': disputed})
            elif record and not record.get('eviction_disputed') and (record['uid'] != uid or not unstarted):
                record.update(eviction_disputed=True, evicted_before_admission=False)
                save(path if evicted else fence, record)
        return evicted or bool(reason)

    def base_observation(self, binding, pod, compatible):
        from control import scratch_resource_name

        status = next((c for c in pod['status'].get('containerStatuses', [])
                       if c['name'] == 'execution'), {})
        digest = (status.get('imageID') or '').split('@')[-1].removeprefix('containerd://')
        if not re.fullmatch(r'sha256:[0-9a-f]{64}', digest):
            return None
        uid = pod['metadata']['uid']
        controller = self.controller(binding)
        config = controller.config
        scratch = allocation_key(binding)
        root = controller.backend.root
        pending = execution_container(pod).get('image') != config.get('helper_image')
        processes = []
        paths = controller._space_journal_paths(scratch)
        with controller.lock:
            for path in paths:
                details = controller.journal_metadata.get(path.name)
                if not details:
                    continue
                _, _, _, background, end, active, owner, version = details
                if active and owner == uid:
                    compatible = compatible and protocol_supported(version)
                    processes.append(dict(operation_id=path.stem.removesuffix('.left'), background=background,
                                          deadline=int(end) if end is not None else None))
        first = deadline = None
        if pending or not compatible:
            path = root / 'base-update.json'
            cached = json.loads(path.read_bytes()) if path.exists() else {}
            if cached.get('pod_uid') == uid:
                first = cached['first_update_detected_at']
                deadline = cached['update_deadline']
            else:
                # Carry an A1 window forward on first contact with the new server.
                path = root / 'execution-v2-spaces' / (scratch_resource_name(scratch) + '.json')
                space = json.loads(path.read_bytes()) if path.exists() else {}
                first = int(space['base_update_since'] if space.get('base_update_uid') == uid
                            else time.time())
                deadline = first + 86400
        return dict(pod_uid=uid, base_digest=digest, compatible=compatible,
                    compatibility_status='compatible' if compatible else 'incompatible',
                    update_pending=pending, first_update_detected_at=first, update_deadline=deadline,
                    immediate_update_requested=config.get('base_apply_immediately', False),
                    live_processes=processes)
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

    def renewals(self, live=None):
        """Generate a renewal only for the observed, non-terminating Pod incarnation."""
        import time
        from control import scratch_resource_name

        if live is None:
            live = self.runner.kube_json(['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json'])
        items = [pod for pod in live.get('items', []) if isinstance(pod, dict)]
        present = {pod.get('metadata', {}).get('name'): pod.get('metadata', {}).get('uid')
                   for pod in items}
        self._prune_helper_verifications(present)
        rows = []
        for pod in items:
            meta = pod.get('metadata', {})
            phase = pod.get('status', {}).get('phase')
            binding, marker = self._bound_pod(pod)
            if binding is None:
                continue
            journal = marker.parent / allocation_key(binding)
            if self._observe_eviction(journal, binding, pod) or not observe_uid(journal, meta.get('uid')):
                continue
            if meta.get('deletionTimestamp') or phase not in ('Running', 'Pending'):
                continue
            ready = any(
                c.get('type') == 'Ready' and c.get('status') == 'True'
                for c in pod.get('status', {}).get('conditions', [])
            )
            if binding['task_id'] is None:
                warm = marker.parent / allocation_key(binding) / 'pool-ready.json'
                ready = warm.exists() and json.loads(warm.read_bytes()) == meta['uid']
            checked = ready
            if ready and not protocol_supported(meta.get('annotations', {}).get(
                    'aidash.run/helper-protocol', LEGACY_HELPER_PROTOCOL)):
                ready = False
            if ready:
                status, _ = self.helper_verification_status(pod, self.runner.execution_pods.config)
                if status != 'verified':
                    # Pending/transport failures block admission but prove no incompatibility.
                    checked = status == 'refused'
                    ready = False
            row = {
                'pod_id': binding['pod_id'],
                'generation': binding['pod_generation'],
                'ready': ready,
            }
            if checked:
                base = self.base_observation(binding, pod, ready)
                if base:
                    row['base'] = base
                    row['ready'] = base['compatible']
            reservation = self._reservation_reading(pod)
            if reservation is not None:
                row['reservation'] = reservation
            capacity = self._capacity_reading(pod)
            if capacity is not None:
                row['capacity'] = capacity
            rows.append(row)
        for marker in self.root.glob('*/placement.json'):
            try:
                binding = json.loads(marker.read_bytes())
                journal = marker.parent / allocation_key(binding)
            except (OSError, ValueError, KeyError, TypeError) as exc:
                log.warning('Cannot read Task Pod placement: ' + str(exc))
                continue
            stopped = journal / 'stopped.json'
            terminal = retirement(journal, binding['pod_generation'])
            if terminal and terminal.get('reason') == 'pod_updated' and not stopped.is_file():
                # The decision is durable, but stop and receipt recovery are still in flight.
                for row in rows:
                    if (row['pod_id'], row['generation']) == (binding['pod_id'], binding['pod_generation']):
                        row['ready'] = False
                continue
            if stopped.is_file() or terminal:
                reason = (terminal.get('reason', 'pod_evicted') if terminal
                          else json.loads(stopped.read_bytes()).get('reason'))
                reported = next((item for item in rows
                                 if (item['pod_id'], item['generation']) ==
                                 (binding['pod_id'], binding['pod_generation'])), None)
                row = {
                    'pod_id': binding['pod_id'],
                    'generation': binding['pod_generation'],
                    'ready': False,
                    'ended': 'startup_failed' if reason == 'startup_failed'
                             else 'lost' if reason in ('pod_lost', 'pod_oom', 'pod_evicted')
                             else 'stopped',
                }
                name = scratch_resource_name(allocation_key(binding))
                if name in present and (not terminal or present[name] == terminal['uid']):
                    # The capacity wait (D10) is only meaningful while Kubernetes
                    # still holds the Pod; the server records it with the end.
                    if reason in ('pod_oom', 'pod_evicted'):
                        row['capacity'] = 'evicted'
                else:
                    row['gone'] = True
                if reported is not None:
                    # Keep the live reservation reading with the end report.
                    reported.update(row)
                else:
                    rows.append(row)
        return {
            'observed_at': int(time.time()),
            'pods': rows,
            'warm_pool_size': self.runner.execution_pods.config.get('warm_pool_size', 2),
        }

    def service(self, live, now=None):
        """Apply D13 (readiness deadline), D14 (orphans) and D4-D6 (resize) each tick."""
        import time

        now = time.time() if now is None else now
        items = [pod for pod in live.get('items', []) if isinstance(pod, dict)]
        self._sweep_orphans(items, now)
        live_keys = set()
        for pod in items:
            meta = pod.get('metadata', {})
            binding, _ = self._bound_pod(pod)
            if binding is None:
                continue
            key = (binding['pod_id'], binding['pod_generation'])
            journal = self.root / key[0] / allocation_key(binding)
            evicted = self._observe_eviction(journal, binding, pod)
            if meta.get('deletionTimestamp'):
                continue
            live_keys.add(key)
            terminal = retirement(journal, key[1])
            if terminal or evicted:
                if terminal and terminal['uid'] == meta.get('uid'):
                    try:
                        with self.locks[key[0]]:
                            current, _ = self._bound_pod(pod)
                            if current == binding and not (journal / 'stopped.json').exists():
                                self.controller(binding).stop(
                                    allocation_key(binding), reason=terminal.get('reason', 'pod_evicted'))
                    except Exception as exc:
                        log.warning('Task Pod retirement pending: ' + str(exc))
                continue
            for condition in (pod.get('status', {}) or {}).get('conditions') or []:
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

    def _delete_uid(self, meta):
        namespace = self.runner.execution_pods.config['namespace']
        endpoint = '/api/v1/namespaces/' + namespace + '/pods/' + meta['name']
        result = self.runner.kube(
            ['delete', '--raw', endpoint, '-f', '-'],
            data=json.dumps({'preconditions': {'uid': meta['uid']}}).encode(), check=False,
        )
        return result.returncode == 0

    def _owned(self, pod, identity, now):
        if identity is None:
            # A missing annotation cannot invalidate a lease for this exact Pod name.
            from control import scratch_resource_name

            name = pod['metadata']['name']
            for (pod_id, generation), deadline in self.deadlines.copy().items():
                if deadline > now and name == scratch_resource_name(f'task-{pod_id}-{generation}'):
                    return True
            for marker in self.root.glob('*/placement.json'):
                try:
                    if scratch_resource_name(allocation_key(json.loads(marker.read_bytes()))) == name:
                        return True
                except (OSError, ValueError, KeyError, TypeError):
                    continue
            return False
        key = (identity['pod_id'], identity['pod_generation'])
        if self.deadlines.get(key, 0) > now:
            return True
        marker = self.root / key[0] / 'placement.json'
        try:
            return pod_identity(json.loads(marker.read_bytes())) == pod_identity(identity)
        except FileNotFoundError:
            return False
        except (OSError, ValueError, KeyError, TypeError):
            # An unreadable journal cannot prove abandonment.
            return True

    def _sweep_orphans(self, items, now):
        """Wait for two minutes without a marker or live placement lease (D14)."""
        present = {pod.get('metadata', {}).get('name') for pod in items}
        for name in self.orphan_seen.keys() - present:
            self.orphan_seen.pop(name)
        for pod in items:
            meta = pod.get('metadata', {})
            name, uid = meta.get('name'), meta.get('uid')
            identity = self._placement_identity(pod)
            if (not name or not uid or meta.get('deletionTimestamp')
                    or self._owned(pod, identity, now)):
                self.orphan_seen.pop(name, None)
                continue
            seen_uid, first = self.orphan_seen.get(name, (None, None))
            if uid != seen_uid:
                self.orphan_seen[name] = (uid, now)
                continue
            if now - first < 120:
                continue
            owner = identity['pod_id'] if identity else name
            with self.locks[owner], self.lease_locks[owner]:
                if self._owned(pod, identity, now):
                    self.orphan_seen.pop(name, None)
                    continue
                if self._delete_uid(meta):
                    self.orphans_deleted += 1
                    self.orphan_seen.pop(name, None)
                    log.info('deleted orphan Task Pod ' + name)
        return self.orphans_deleted

    def _startup_deadline(self, pod, binding, now):
        """A Pod Running five minutes without the bootstrap receipt is startup_failed (D13)."""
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
        controller = self.controller(binding)
        if (controller.backend.root / 'stopped.json').exists():
            return True
        log.warning('Task Pod ran five minutes without the bootstrap receipt; deleting ' +
                    scratch_resource_name(allocation_key(binding)))
        controller.stop(allocation_key(binding), reason='startup_failed')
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

    def _reservation_journal(self, binding):
        return self.root / binding['pod_id'] / allocation_key(binding) / 'reservation.json'

    def _load_reservation_state(self, binding):
        path = self._reservation_journal(binding)
        try:
            state = json.loads(path.read_bytes())
        except (FileNotFoundError, OSError, ValueError):
            return {}
        return state if isinstance(state, dict) else {}

    def _save_reservation_state(self, binding, state):
        from runner_journal import save

        path = self._reservation_journal(binding)
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        save(path, state)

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
        state = self.reservation_state.get(key)
        if state is None:
            state = self._load_reservation_state(binding)
            if state.get('pod_uid') != uid:
                state = {}
            self.reservation_state[key] = state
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
            state['pod_uid'] = uid
            self._save_reservation_state(binding, state)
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

    def start_monitor(self):
        import time
        from threading import Thread

        for marker in self.root.glob('*/placement.json'):
            binding = json.loads(marker.read_bytes())
            self.controller(binding).recover_commands()
        self.last_renewals = {'observed_at': 0, 'pods': []}

        def monitor():
            while True:
                started = time.monotonic()
                try:
                    self.last_renewals = self.renewals()
                except Exception as exc:
                    log.warning('Task Pod lease renewal failed: ' + str(exc))
                time.sleep(max(0.1, 10 - (time.monotonic() - started)))

        def reservation():
            # Separate from lease renewal: a slow guard read or resize patch must
            # not delay renewals past the server's 30-second lease.
            while True:
                started = time.monotonic()
                try:
                    live = self.runner.kube_json(
                        ['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json']
                    )
                    self.service(live)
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
            # Separate from lease renewal: host statvfs guard calls must never
            # delay renewals past the server's 30-second lease.
            while True:
                started = time.monotonic()
                try:
                    self.sample_storage()
                except Exception as exc:
                    log.warning('Task Pod storage sampling failed: ' + str(exc))
                time.sleep(max(0.1, STORAGE_SAMPLE_INTERVAL_SECONDS - (time.monotonic() - started)))

        Thread(target=monitor, name='task-pod-leases', daemon=True).start()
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
        return local['cache_command']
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
        p['metadata']['name']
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
    return backend.command + [
        '--namespace',
        guard['namespace'],
        'exec',
        '-i',
        ready[0],
        '-c',
        guard.get('container', 'guard'),
        '--',
        'python3',
        '-I',
        '/opt/aidash/node_cache.py',
    ]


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
    if not observe_uid(backend.root, pod['metadata']['uid']):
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
