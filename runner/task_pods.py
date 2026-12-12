"""Placement for the server-owned, version 3 Task Pod protocol."""

from collections import defaultdict
import json
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from uuid import UUID

from runner_log import get_logger

log = get_logger('task_pods')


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


class TaskBackend:
    """Bind all exec transports, including streamed operations, to the accepted generations."""

    def __init__(self, runner, binding, root):
        self.runner, self.binding, self.root = runner, binding, root
        self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.command = runner.command
        self.environment = runner.environment

    def mark_stopped(self, reason):
        from runner_journal import save

        save(self.root / 'stopped.json', {'reason': reason})

    def __getattr__(self, name):
        return getattr(self.runner, name)

    def prepare_helper_exec(self, arguments):
        from execution_pod import base_command

        arguments, bundle = self.runner.prepare_helper_exec(arguments)
        if arguments[:1] == ['exec'] and '--' in arguments and '-c' in arguments:
            if arguments[arguments.index('-c') + 1] == 'execution':
                split = arguments.index('--') + 1
                deadline = self.runner.task_pods.deadlines.get(
                    (self.binding['pod_id'], self.binding['pod_generation']), 0
                )
                guard = base_command(
                    'fenced-exec', json.dumps(self.binding, sort_keys=True), str(deadline)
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
        self.pool_workers = set()
        self.deadlines = {}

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
        self.deadlines[key] = max(self.deadlines.get(key, 0), deadline)

    def controller(self, binding):
        from execution_pod import ExecutionPodController

        pods = self.runner.execution_pods
        key = allocation_key(binding)
        controller = self.controllers.get(key)
        if controller is None or controller.backend.binding != binding:
            backend = TaskBackend(self.runner, binding, self.root / binding['pod_id'] / key)
            config = dict(pods.config, claim_name='task-layer-' + binding['layer_id'])
            controller = self.controllers[key] = ExecutionPodController(backend, config)
        # A warm request can cache a controller before the image probe succeeds.
        admitted = pods.admitted
        if admitted:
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
        return total

    def request(self, task, path, body, dispatch):
        from execution_pod import stale_generation
        from runner_journal import save

        binding = placement(body['placement'], task)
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
            if previous and previous != binding:
                same_layer = (
                    previous['layer_id'] == binding['layer_id']
                    and previous['scratch_space_id'] == logical
                    and previous['task_id'] in (None, task)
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
            if path == '/v2/layer/checkpoint' and previous is None and body.get('snapshot') is not True:
                self.confirm(key, body['lease_expires_at'])
                controller = self.controller(binding)
                if controller._get('pvc', controller.config['claim_name']) is None:
                    # The Stint can end before the first Pod ensure. Without a
                    # mounted Layer or an existing claim, there are no bytes to upload.
                    UUID(body['stint_id'])
                    return {'local': False}
            if path == '/v2/layer/prune-chunk':
                from base_transfer import receive

                self.confirm(key, body['lease_expires_at'])
                return receive(self.staging(binding), path, body)
            if path in ('/v2/files/usage', '/v2/layer/prune'):
                from control import scratch_resource_name
                controller = self.controller(binding)
                allocation = allocation_key(binding)
                if not controller._get('pod', scratch_resource_name(allocation)):
                    self.confirm(key, body['lease_expires_at'])
                    route = '/v2/layer/usage' if path == '/v2/files/usage' else path
                    return dispatch(controller, route, dict(body, scratch_space_id=allocation))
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
                if not claim and path not in (
                    '/v2/pods/ensure',
                    '/v2/pods/delete',
                    '/v2/runs/stop',
                    '/v2/runs/stop_sessions',
                    '/v2/layer/checkpoint',
                    '/v2/layer/quiesce',
                ):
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
                    self.controller(previous).stop(allocation_key(previous), reason='pod_lost')
                    self.forget(previous)
                marker.parent.mkdir(exist_ok=True, mode=0o700)
                save(marker, binding)
            else:
                self.confirm(key, body['lease_expires_at'])
            controller = self.controller(binding)
            if path == '/v2/pods/ensure' and (controller.backend.root / 'stopped.json').exists():
                raise stale_generation(
                    'stopped_pod_needs_new_generation', 'Stopped Task Pod requires a new generation',
                    **fence_detail(binding, previous),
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
            if body['action'] == 'retire':
                if previous:
                    self.controller(previous).delete(allocation_key(previous))
                    self.forget(previous)
                marker.parent.mkdir(mode=0o700, exist_ok=True)
                tombstone = marker.parent / 'retired.json'
                last = json.loads(tombstone.read_bytes()) if tombstone.exists() else 0
                save(tombstone, max(last, generation))
                return {'retired': True}
            tombstone = marker.parent / 'retired.json'
            if tombstone.exists() and json.loads(tombstone.read_bytes()) >= generation:
                raise stale_generation(
                    'pool_allocation_retired', 'pool allocation retired',
                    pod_id=pod, requested_pod_generation=generation,
                    retired_pod_generation=json.loads(tombstone.read_bytes()),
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
        self.controllers.pop(allocation_key(binding), None)
        self.deadlines.pop((binding['pod_id'], binding['pod_generation']), None)

    def space_staging(self, space):
        return self.root / 'base-transfer' / space

    def staging(self, binding):
        return self.space_staging(binding['scratch_space_id'])

    def materialize(self, backend, guard, request):
        from base_transfer import materialize

        materialize(backend, guard, request, self.staging(backend.binding))

    def renewals(self):
        """Generate a renewal only for the observed, non-terminating Pod incarnation."""
        import time
        from control import scratch_resource_name

        live = self.runner.kube_json(['get', 'pods', '-l', 'aidash.run/task-layer', '-o', 'json'])
        rows = []
        for pod in live['items']:
            meta = pod['metadata']
            if meta.get('deletionTimestamp') or pod.get('status', {}).get('phase') not in (
                'Running',
                'Pending',
            ):
                continue
            identity = json.loads(meta['annotations']['aidash.run/task-placement'])
            if meta['name'] != scratch_resource_name(allocation_key(identity)):
                continue
            marker = self.root / identity['pod_id'] / 'placement.json'
            if not marker.exists():
                continue
            binding = json.loads(marker.read_bytes())
            if pod_identity(binding) != pod_identity(identity):
                continue
            if not observe_uid(marker.parent / allocation_key(binding), meta['uid']):
                continue
            ready = any(
                c.get('type') == 'Ready' and c.get('status') == 'True'
                for c in pod.get('status', {}).get('conditions', [])
            )
            if binding['task_id'] is None:
                warm = marker.parent / allocation_key(binding) / 'pool-ready.json'
                ready = warm.exists() and json.loads(warm.read_bytes()) == meta['uid']
            rows.append(
                {
                    'pod_id': binding['pod_id'],
                    'generation': binding['pod_generation'],
                    'ready': ready,
                }
            )
        for marker in self.root.glob('*/placement.json'):
            binding = json.loads(marker.read_bytes())
            journal = marker.parent / allocation_key(binding)
            stopped = journal / 'stopped.json'
            if stopped.is_file():
                reason = json.loads(stopped.read_bytes()).get('reason')
                rows.append(
                    {
                        'pod_id': binding['pod_id'],
                        'generation': binding['pod_generation'],
                        'ready': False,
                        'ended': 'lost' if reason == 'pod_lost' else 'stopped',
                    }
                )
        return {
            'observed_at': int(time.time()),
            'pods': rows,
            'warm_pool_size': self.runner.execution_pods.config.get('warm_pool_size', 2),
        }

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

        def idle():
            from base_transfer import expire_transfers

            while True:
                try:
                    expire_transfers(self.root / 'base-transfer', time.time() - 3600)
                except OSError as exc:
                    log.warning('Space Base staging cleanup failed: ' + str(exc))
                for controller in list(self.controllers.values()):
                    if controller.backend.binding['task_id'] is None:
                        continue
                    try:
                        controller.stop_idle()
                    except Exception as exc:
                        log.warning('Task Pod idle check failed: ' + str(exc))
                time.sleep(30)

        Thread(target=monitor, name='task-pod-leases', daemon=True).start()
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
                    'command': [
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
        from runner_journal import save

        save(backend.root / 'pool-ready.json', pod['metadata']['uid'])
        return
    from execution_pod import base_command

    backend.runner.kube(
        ['exec', pod_name, '-c', 'execution', '--']
        + base_command('claim-task', json.dumps(binding, sort_keys=True))
    )
