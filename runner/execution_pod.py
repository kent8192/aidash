"""Scheduling primitives for commands sharing an Execution Pod."""
from collections import Counter
from concurrent.futures import Future, ThreadPoolExecutor
from subprocess import TimeoutExpired
from threading import Lock, RLock, Thread
from helper_protocol import (BINARY, IMAGE_BINARY, HELPER_PROTOCOL, LEGACY_HELPER_PROTOCOL, protocol_supported,
                             release, rust_pod, verify_pod)
from runner_log import get_logger, logfmt

log = get_logger('execution_pod')

STOP_RETRY_SECONDS = 15 * 60
LATE_RESULT_SECONDS = 24 * 60 * 60
OUTPUT_RETRY_SECONDS = 60
FOLD_SCOPE_SECONDS = 2
# Local and cloud drivers create a volume in seconds to tens of seconds; the
# margin covers a heavily loaded test host (#1832).
VOLUME_PROVISION_SECONDS = 120
# Late result observation lasts 24h; leave one 15-minute stop retry window as
# margin. RunnerHttp's v2 command calls time out after 30s and its execution_pod
# adapter does not retry requests itself (crates/aidash-integrations/src/runner).
JOURNAL_RETENTION_SECONDS = max(LATE_RESULT_SECONDS, STOP_RETRY_SECONDS) + STOP_RETRY_SECONDS
# RunnerHttp allows up to 15 minutes for a session start. Keep a full day
# after a stop for requests already dispatched, including across restarts.
SESSION_FENCE_RETENTION_SECONDS = 24 * 60 * 60
REFUSAL_RETENTION_SECONDS = 7 * 86400
# Keep 10% of the Runner state volume available for updates to accepted operations.
# The free space the Runner keeps on its state volume so that journal records
# and command output can still be written and the host disk is never filled
# (ADR 0146). A journal record is a few KiB. A share of the volume would refuse
# with tens of GB free on a large disk.
RUNNER_MIN_FREE_BYTES = 1 << 30
RUNNER_MIN_FREE_ENV = 'AIDASH_RUNNER_MIN_FREE_BYTES'


def runner_min_free_bytes():
    """The configured free-space floor in bytes, `RUNNER_MIN_FREE_BYTES` by default."""
    import os
    value = os.environ.get(RUNNER_MIN_FREE_ENV)
    if value is None:
        return RUNNER_MIN_FREE_BYTES
    if not value.isdigit():
        raise ValueError(f'{RUNNER_MIN_FREE_ENV} must be a whole number of bytes')
    return int(value)


def gibibytes(count):
    return f'{count / (1 << 30):.1f} GiB'
BACKGROUND_RETENTION_SECONDS = 7 * 86400
# Allow the Pod supervisor to reap descendants and persist its result before sending a backup stop.
BACKGROUND_STOP_GRACE_SECONDS = 60
# One batched exec per Pod every 5 s bounds polling traffic and exit notification lag.
BACKGROUND_POLL_SECONDS = 5
POD_OOM_MESSAGE = 'The Task Pod ran out of memory and was stopped; Scratch Space files are kept.'
# Restore observation of individual operations after three failed batched polls.
BACKGROUND_POLL_FAILURES = 3
# Leave time to return the startup result within the Runner's 30 s command transport.
BACKGROUND_START_SECONDS = 25
IDLE_MONITOR_SECONDS = 30


def background_deadline(record):
    if (record.get('background') and record.get('kind') == 'shell'
            and record.get('running_at') is not None and record.get('time_limited')):
        return record['running_at'] + record['timeout_seconds']
    return None


def background_end_pending(record):
    return ((record.get('status') in ('queued', 'running', 'interrupted')
             or (record.get('status') == 'failed' and record.get('stop_pending')))
            and not record.get('run_stop_confirmed') and not record.get('pod_stop_confirmed'))
# How long a Python interpreter may take to show a terminal result once its stop was accepted. After the
# stop signal the in-Pod supervisor (sandbox_v2.run_supervised) kills and reaps the interpreter's processes
# within 5 s, joins its output readers for FORWARD_GRACE_SECONDS (5 s), drains a reader that is still held
# open for up to 30 s more, and gives up on each of the two readers after 0.5 s: 5 + 5 + 30 + 1 = 41 s.
# A session records no system changes (record_changes is off for kind `session`), so no tree scan adds to
# that. The other 19 s are for the 5 s kubectl exec of each result read and for scheduling.
PYTHON_STOP_SECONDS = 60
RUN_SESSION_KINDS = frozenset(("python_session", "python_cell", "mcp_session"))
BROWSER_SHM_BYTES = 512 << 20
# Incumbent Pods retained across a Runner upgrade may still hold the legacy Python wrapper.
BROWSER_DIR = '/opt/aidash/browser'
SANDBOX_TOOLS = '/opt/aidash/aidash-sandbox-tools'


def browser_command(action):
    # Select once inside the guest so incumbent Python browser Pods keep state export
    # and cleanup working during drain without retrying a possibly completed call.
    return ('/bin/sh', '-c',
            f'if [ -x {SANDBOX_TOOLS} ]; then exec {SANDBOX_TOOLS} browser {action} "$@"; '
            f'elif [ -f {BROWSER_DIR}/{action}.py ]; then exec python3 -I {BROWSER_DIR}/{action}.py "$@"; '
            'else exit 127; fi', 'browser')


HELPER_PYTHON = ['/.aidash-helpers/loader', '--library-path',
                 '/.aidash-helpers/lib:/.aidash-helpers/python/lib',
                 '/.aidash-helpers/python/bin/python3', '-I']


def helper_command(*args):
    """Select a streamed helper entry in the controller's exec transport."""
    return [*HELPER_PYTHON, '/.aidash-helpers/sandbox_v2.py', *args]


def prepare_command(static):
    if static:
        return [IMAGE_BINARY, 'prepare']
    return ['python3', '-I', '-c',
            "import runpy, sys; from pathlib import Path; "
            "Path('/opt/aidash/system_changes.py').is_file() or sys.exit(78); "
            "runpy.run_path('/opt/aidash/prepare_helpers.py', run_name='__main__')"]


def base_command(*args, static=False):
    if static:
        return [BINARY, *args]
    # A Deployment may keep its previous, digest-pinned base during a Runner
    # upgrade. Its immutable mount still has the legacy startup entry point.
    bootstrap = (
        "from pathlib import Path; import runpy; "
        "p = Path('/.aidash-helpers/pod_base.py'); "
        "runpy.run_path(str(p if p.is_file() else p.with_name('sandbox_v2.py')), run_name='__main__')"
    )
    return [*HELPER_PYTHON, '-c', bootstrap, *args]


def chroot_helper_command(*args):
    import os
    if os.path.isfile('/.aidash-helpers/pod_base.py'):
        return base_command('chroot', *args)
    return helper_command('chroot', *args)


def guest_helper_command(module, *args, guest_python=False, static=False):
    """Run a trusted session client inside the reduced guest process."""
    from pathlib import Path
    if static and module == 'mcp_session':
        return [BINARY, 'mcp', *args]
    source = Path(__file__).with_name(module + '.py').read_text(encoding='utf-8')
    return [*(['python3', '-I'] if (guest_python or static) else HELPER_PYTHON), '-c', source, *args]


def verify_adopted_result(result, key):
    import hashlib
    import hmac
    import json
    if not isinstance(result, dict) or not isinstance(key, bytes) or not isinstance(result.get('auth'), str):
        return False
    payload = {name: value for name, value in result.items() if name != 'auth'}
    data = json.dumps(payload, sort_keys=True, separators=(',', ':')).encode()
    return hmac.compare_digest(result['auth'], hmac.new(key, data, hashlib.sha256).hexdigest())


class CommandQueue:
    """Queue foreground commands and track independent Python sessions."""

    def __init__(self, command_slots=8):
        self._executor = ThreadPoolExecutor(max_workers=command_slots, thread_name_prefix='execution-pod')
        self._lock = Lock()
        self._workers = {}
        self._closed = False

    def submit(self, run_id, command, execute):
        if not isinstance(run_id, str) or not run_id:
            raise ValueError('run_id must be a nonempty string')
        with self._lock:
            if self._closed:
                raise RuntimeError('command scheduler is closed')
            future = self._executor.submit(execute, command)
            self._workers[future] = (run_id, None)
        future.add_done_callback(self._forget)
        return future

    def _forget(self, future):
        with self._lock:
            del self._workers[future]

    def submit_session(self, operation_id, execute):
        return self._start(None, operation_id, execute, 'python-session')

    def _start(self, run_id, operation, execute, name):
        future = Future()

        def run():
            try:
                if future.set_running_or_notify_cancel():
                    try:
                        future.set_result(execute(operation))
                    except BaseException as error:
                        future.set_exception(error)
            finally:
                with self._lock:
                    del self._workers[future]

        worker = Thread(target=run, name=name + '-' + str(operation), daemon=True)
        with self._lock:
            if self._closed:
                raise RuntimeError('command scheduler is closed')
            self._workers[future] = (run_id, worker)
            try:
                worker.start()
            except Exception:
                del self._workers[future]
                raise
        return future

    def cancel_waiting(self, run_id):
        with self._lock:
            pending = [future for future, (owner, _) in self._workers.items() if owner == run_id]
        for future in pending:
            future.cancel()

    def close(self, *, wait=True):
        with self._lock:
            self._closed = True
            workers = tuple(self._workers.items())
        for future, _ in workers:
            future.cancel()
        self._executor.shutdown(wait=wait, cancel_futures=True)
        if wait:
            for _, (_, worker) in workers:
                if worker is not None:
                    worker.join()


def system_tree_index(root):
    """Index the image tree without entering runtime mounts or following links."""
    import os
    from pathlib import Path
    import stat

    root = Path(root)
    index = {}
    excluded = {'scratch', 'work', 'proc', 'dev', 'tmp', 'sys', '.aidash-helpers'}
    external_mounts = {Path('var/lib'): 'docker', Path('var/cache'): 'aidash-packages'}
    for directory, dirs, files, fd in os.fwalk(root, follow_symlinks=False):
        relative = Path(directory).relative_to(root)
        if relative == Path('.'):
            dirs[:] = [name for name in dirs if name not in excluded]
            files = [name for name in files if name not in excluded]
        external_mount = external_mounts.get(relative)
        if external_mount:
            dirs[:] = [name for name in dirs if name != external_mount]
            files = [name for name in files if name != external_mount]
        for name in sorted(dirs + files):
            try:
                entry = os.stat(name, dir_fd=fd, follow_symlinks=False)
                target = os.readlink(name, dir_fd=fd) if stat.S_ISLNK(entry.st_mode) else None
            except FileNotFoundError:
                # A concurrent command may remove a path while it is indexed.
                continue
            path = (relative / name).as_posix()
            index[path] = (entry.st_mode, entry.st_size, entry.st_mtime_ns, target)
    return index


def system_tree_diff(before, after):
    """Return deterministic path changes between two indexes."""
    old, new = set(before), set(after)
    return {'added': sorted(new - old),
            'modified': sorted(path for path in old & new if before[path] != after[path]),
            'removed': sorted(old - new)}


def system_image_changed(store, requested_image):
    import json
    import os
    from pathlib import Path
    try:
        fd = os.open(Path(store) / 'image-identity.json', os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        # Legacy roots have no trustworthy identity; require an explicit reset.
        return True
    with os.fdopen(fd, 'rb') as file:
        marker = json.load(file)
    return marker.get('image') != requested_image


def append_change_log(path, run_id, changes):
    """Append one Run's observed system-tree changes to the persistent log."""
    import fcntl
    import json
    import os
    import time

    if not isinstance(run_id, str) or not run_id:
        raise ValueError('run_id must be a nonempty string')
    if set(changes) != {'added', 'modified', 'removed'} or any(
            not isinstance(paths, list) or any(not isinstance(path, str) for path in paths)
            for paths in changes.values()):
        raise ValueError('invalid change list')
    record = {'run_id': run_id, 'changes': changes, 'recorded_at': time.time()}
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'a', encoding='utf-8') as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        file.write(json.dumps(record, separators=(',', ':')) + '\n')
        file.flush()
        os.fsync(file.fileno())


def read_change_log(path):
    """Read complete records from a persistent change log."""
    import fcntl
    import json
    import os

    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return []
    with os.fdopen(fd, encoding='utf-8') as file:
        fcntl.flock(file, fcntl.LOCK_SH)
        return [json.loads(line) for line in file]


def tenant_proxy_endpoint(config, credential):
    """Route using the Tenant in the credential supplied by the trusted API.

    Every gateway verifies the complete signed credential before forwarding.
    """
    endpoints = config.get('tenant_proxy_endpoints', {})
    if not endpoints:
        return config.get('proxy_endpoint')
    import base64
    import binascii
    try:
        prefix, _space, encoded, _run, _signature = credential.split('.')
        if prefix != 'aidash-run-v1':
            raise ValueError
        tenant = base64.b64decode(encoded + '=' * (-len(encoded) % 4),
                                  altchars=b'-_', validate=True).decode('utf-8')
        if not tenant:
            raise ValueError
    except (AttributeError, binascii.Error, ValueError):
        raise ValueError('invalid Tenant identity in proxy credential') from None
    return endpoints.get(tenant, config.get('proxy_endpoint'))


def pod_proxy_url(endpoint, credential):
    """The proxy address a Pod uses, carrying its credential to the Egress gateway."""
    import re
    from urllib.parse import urlsplit, urlunsplit
    if credential is None:
        return endpoint
    if not isinstance(credential, str) or not re.fullmatch(r'[A-Za-z0-9._-]{1,512}', credential):
        raise ValueError('invalid egress credential')
    parts = urlsplit(endpoint)
    return urlunsplit(parts._replace(netloc=f'aidash:{credential}@{parts.netloc}'))


def validate_cwd(cwd):
    if not isinstance(cwd, str) or '\x00' in cwd or cwd.startswith('/') or '..' in cwd.split('/'):
        raise ValueError('cwd must be relative to /work')


def _pod_process_limit_message(limit):
    return (f'The Execution Pod process limit ({limit} threads) was reached; all {limit} threads are in use. '
            'Use fewer simultaneous processes, for example make -j4, or stop a Background process and retry.')


def pod_cpu_millis(settings):
    if 'cpu_millis' in settings:
        millis = settings['cpu_millis']
        if type(millis) is not int or millis <= 0:
            raise ValueError('cpu_millis must be a positive integer')
        return millis
    cpu = settings['cpu']
    if type(cpu) is not int or cpu <= 0:
        raise ValueError('cpu must be a positive integer')
    return cpu * 1000


def execution_manifests(settings, config):
    """Build the durable claim and sandbox Pod for one Scratch Space."""
    import hashlib
    import re
    from urllib.parse import urlsplit
    from control import scratch_resource_name

    if settings.get('shared_pod', False) is not False:
        raise ValueError('Shared Task Pod isolation has not been verified')
    name = scratch_resource_name(settings['scratch_space_id'])
    static = release(config)[0] == 'rust'
    for image in (settings['image'], config['helper_image']):
        if not isinstance(image, str) or not re.search(r'@sha256:[0-9a-f]{64}$', image):
            raise ValueError('execution and helper images must be digest pinned')
    cpu_millis = pod_cpu_millis(settings)
    max_cpu = config.get('max_cpu', 256)
    if type(max_cpu) is not int or max_cpu <= 0 or cpu_millis > max_cpu * 1000:
        raise ValueError('cpu exceeds the Deployment ceiling')
    for key in ('memory_bytes', 'capacity_bytes'):
        if type(settings[key]) is not int or settings[key] <= 0:
            raise ValueError(key + ' must be a positive integer')
    for key, ceiling in (('memory_bytes', config.get('max_memory_bytes', 1 << 40)),
                         # Unset is no ceiling (#1168 decision 4): the cluster's
                         # storage bounds a volume, and refuses what it cannot provision.
                         ('capacity_bytes', config.get('max_capacity_bytes'))):
        if key == 'capacity_bytes' and ceiling in (None, 0):
            continue
        if type(ceiling) is not int or ceiling <= 0 or settings[key] > ceiling:
            raise ValueError(key + ' exceeds the Deployment ceiling')
    for slots in (settings.get('command_slots', 32), config.get('max_command_slots', 32)):
        if type(slots) is not int or slots < 1:
            raise ValueError('command_slots must be a positive integer')
    docker = settings['docker_enabled']
    if type(docker) is not bool:
        raise ValueError('docker_enabled must be a boolean')
    if docker and not config.get('allow_docker', False):
        raise ValueError('Docker execution is not permitted by the Deployment')
    if docker and not config.get('node_guard_enabled'):
        raise ExecutionPodError('admission_unverified', 'Docker execution requires the Sentry node guard; operator action required')
    if docker and (not config.get('docker_runtime_class') or
                   config['docker_runtime_class'] == config['runtime_class']):
        raise ValueError('Docker requires a separate raw-socket RuntimeClass')
    metadata = {'name': name, 'namespace': config['namespace']}
    claim = {'apiVersion': 'v1', 'kind': 'PersistentVolumeClaim', 'metadata': dict(metadata),
             'spec': {'accessModes': ['ReadWriteOnce'],
                      'resources': {'requests': {'storage': str(settings['capacity_bytes'])}}}}
    if config.get('storage_class'):
        claim['spec']['storageClassName'] = config['storage_class']
    capabilities = ['SYS_ADMIN', 'SYS_CHROOT', 'SETPCAP', 'CHOWN', 'DAC_OVERRIDE',
                    'FOWNER', 'FSETID', 'SETGID', 'SETUID', 'MKNOD', 'SETFCAP', 'KILL']
    if docker:
        capabilities += ['NET_ADMIN', 'NET_RAW']
    security = {'runAsUser': 0, 'allowPrivilegeEscalation': False,
                'capabilities': {'drop': ['ALL'], 'add': capabilities},
                'seccompProfile': {'type': 'RuntimeDefault'}}
    init_security = {'runAsUser': 0, 'allowPrivilegeEscalation': False,
                     'capabilities': {'drop': ['ALL']},
                     'seccompProfile': {'type': 'RuntimeDefault'}}
    volumes = [{'name': 'scratch', 'persistentVolumeClaim': {'claimName': name}},
               {'name': 'helpers', 'emptyDir': {}},
               {'name': 'operations', 'emptyDir': {'medium': 'Memory', 'sizeLimit': str(64 << 20)}},
               {'name': 'tmp', 'emptyDir': {'medium': 'Memory',
                                            'sizeLimit': str(min(settings['memory_bytes'], 1 << 30))}},
               # Chromium needs a real shared-memory mount (aidash_domain::browser::SHM_BYTES); the
               # command root binds /dev recursively, so commands see it at /dev/shm too.
               {'name': 'shm', 'emptyDir': {'medium': 'Memory', 'sizeLimit': str(BROWSER_SHM_BYTES)}}]
    mounts = [{'name': 'scratch', 'mountPath': '/scratch-system'},
              {'name': 'helpers', 'mountPath': '/.aidash-helpers', 'readOnly': True},
              {'name': 'operations', 'mountPath': '/scratch-system/operations'},
              {'name': 'tmp', 'mountPath': '/tmp'},
              {'name': 'shm', 'mountPath': '/dev/shm'}]
    if docker:
        volumes.append({'name': 'docker', 'emptyDir': {'medium': 'Memory'}})
        mounts.append({'name': 'docker', 'mountPath': '/docker-storage'})
    from task_pod_reservation import cpu_quantity as cpu_quantity_text
    from task_pod_reservation import resolve as resolve_reservation
    reservation = resolve_reservation(settings, cpu_millis, settings['memory_bytes'])
    capacity = {'cpu': cpu_quantity_text(cpu_millis), 'memory': str(settings['memory_bytes'])}
    start = {'cpu': cpu_quantity_text(reservation['start_cpu_millis']),
             'memory': str(reservation['start_memory_bytes'])}
    # CPU and memory live only at Pod level.  A container-level request is a lower
    # bound the resize subresource enforces against the pod-level request, so the
    # floor would never be reachable; a container-level limit without a request is
    # defaulted back into a request.  The pod-level limit is the capacity ceiling.
    storage = {'requests': {'ephemeral-storage': str(1 << 30)},
               'limits': {'ephemeral-storage': str(1 << 30)}}
    podspec = {'runtimeClassName': config['docker_runtime_class'] if docker else config['runtime_class'],
               'restartPolicy': 'Never',
               'automountServiceAccountToken': False, 'enableServiceLinks': False,
               'hostNetwork': False, 'hostPID': False, 'hostIPC': False,
               'resources': {'requests': start, 'limits': capacity},
               'initContainers': [
                   {'name': 'helpers', 'image': config['helper_image'],
                    'command': prepare_command(static),
                    'securityContext': init_security, 'resources': storage,
                    'volumeMounts': [{'name': 'helpers', 'mountPath': '/helpers'},
                                     {'name': 'scratch', 'mountPath': '/scratch-system'}]},
                   {'name': 'image-root', 'image': settings['image'],
                    'command': base_command('image-environment', static=static), 'terminationMessagePolicy': 'FallbackToLogsOnError',
                    'env': [{'name': key, 'value': ''} for key in ('LD_PRELOAD', 'LD_AUDIT', 'LD_LIBRARY_PATH', 'PYTHONPATH', 'PYTHONHOME')] +
                           [{'name': 'AIDASH_IMAGE_ID', 'value': settings['image']}],
                    'securityContext': init_security, 'resources': storage,
                    'volumeMounts': [{'name': 'image-env', 'mountPath': '/run/aidash-image'},
                                     {'name': 'helpers', 'mountPath': '/.aidash-helpers', 'readOnly': True}]},
               ],
               'containers': [{'name': 'execution', 'image': config['helper_image'],
                               'command': base_command('bootstrap', static=static), 'terminationMessagePolicy': 'FallbackToLogsOnError',
                               'readinessProbe': {'exec': {'command': base_command('ready', static=static)},
                                                  'periodSeconds': 2, 'timeoutSeconds': 5},
                               'env': [{'name': 'AIDASH_DOCKER_ENABLED', 'value': str(docker).lower()},
                                       {'name': 'AIDASH_POD_UID',
                                        'valueFrom': {'fieldRef': {'fieldPath': 'metadata.uid'}}}],
                               'securityContext': security, 'resources': storage,
                               'volumeMounts': mounts}], 'volumes': volumes}
    podspec['nodeSelector'] = dict(config.get('node_selector', {}))
    podspec['tolerations'] = list(config.get('tolerations', []))
    if docker:
        tenant = settings.get('tenant_id')
        if not isinstance(tenant, str) or not tenant:
            raise ValueError('tenant_id required for Docker execution')
        tenant_label = 'tenant-' + hashlib.sha256(tenant.encode()).hexdigest()[:48]
        if podspec['nodeSelector'].get('aidash.run/tenant', tenant_label) != tenant_label:
            raise ValueError('sandbox selector conflicts with tenant')
        podspec['nodeSelector']['aidash.run/tenant'] = tenant_label
        podspec['tolerations'].append({'key': 'aidash.run/tenant', 'operator': 'Equal',
                                       'value': tenant_label, 'effect': 'NoSchedule'})
    pod = {'apiVersion': 'v1', 'kind': 'Pod', 'metadata': dict(metadata,
           labels={'aidash-sandbox': 'true', 'aidash-v2': 'true'}), 'spec': podspec}
    if config.get('proxy_endpoint'):
        v2_network_policy(config)  # validate before passing the proxy to user processes
        # Loopback (Live previews) and the gateway itself must not be sent through the proxy.
        bypass = 'localhost,127.0.0.1,::1,' + urlsplit(config['proxy_endpoint']).hostname
        podspec['containers'][0]['env'] += [{'name': key, 'value': bypass} for key in ('NO_PROXY', 'no_proxy')]
    from task_pods import configure_task_pod
    configure_task_pod(claim, pod, settings, settings['placement'], config)
    return claim, pod


def largest_free_bytes(listing, storage_class):
    """The largest per-node free storage of `storage_class` in a CSIStorageCapacity list."""
    largest = None
    for item in listing.get('items', ()):
        if item.get('storageClassName') != storage_class:
            continue
        # A volume must fit both the node's free capacity and its largest
        # volume, so the smaller of the two bounds what can be created.
        values = [item.get(field) for field in ('capacity', 'maximumVolumeSize')]
        try:
            bounds = [int(quantity_bytes(value)) for value in values if value is not None]
        except ValueError:
            continue
        if not bounds:
            continue
        free = min(bounds)
        largest = free if largest is None else max(largest, free)
    return largest


def minimum_storage_bytes(listing, storage_class):
    """The largest positive minimumVolumeSize published for `storage_class`, if any."""
    minimum = None
    for item in listing.get('items', ()):
        if not isinstance(item, dict) or item.get('storageClassName') != storage_class:
            continue
        value = item.get('minimumVolumeSize')
        if value is None:
            continue
        try:
            parsed = int(quantity_bytes(value))
        except ValueError:
            continue
        if parsed > 0:
            minimum = parsed if minimum is None else max(minimum, parsed)
    return minimum


def trustworthy_csi_pool_capacity(listing, storage_class, provisioner=''):
    """Whether CSIStorageCapacity publishes usable pool capacity for `storage_class`."""
    if not isinstance(listing, dict) or not storage_class:
        return False
    local_provisioner = provisioner in ('topolvm.io', 'local.csi.openebs.io')
    valid = 0
    for item in listing.get('items', ()):
        if not isinstance(item, dict) or item.get('storageClassName') != storage_class:
            continue
        raw_capacity = item.get('capacity')
        if raw_capacity is None:
            continue
        try:
            capacity = int(quantity_bytes(raw_capacity))
        except ValueError:
            continue
        if capacity < 0:
            continue
        if local_provisioner:
            selector = item.get('nodeTopology') or {}
            if not (selector.get('matchLabels') or selector.get('matchExpressions')):
                return False
        valid += 1
    return valid > 0


def quantity_bytes(value):
    """Parse a Kubernetes storage quantity without losing precision."""
    import re
    from decimal import Decimal, InvalidOperation
    match = re.fullmatch(r'([+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+))([eE][+-]?[0-9]+|[numkMGTPE]|[KMGTPE]i)?', str(value))
    if not match:
        raise ValueError('invalid Kubernetes storage quantity')
    number, suffix = match.groups()
    try:
        result = Decimal(number)
        if suffix and suffix.startswith(('e', 'E')) and len(suffix) > 1 and suffix[1] in '+-0123456789':
            result *= Decimal(10) ** int(suffix[1:])
        elif suffix in ('n', 'u', 'm'):
            result *= {'n': Decimal('1e-9'), 'u': Decimal('1e-6'), 'm': Decimal('1e-3')}[suffix]
        elif suffix and suffix.endswith('i'):
            result *= 1024 ** ('KMGTPE'.index(suffix[0]) + 1)
        elif suffix:
            result *= 1000 ** ('kMGTPE'.index(suffix) + 1)
        if not result.is_finite() or result < 0:
            raise ValueError('invalid Kubernetes storage quantity')
        return result
    except (InvalidOperation, OverflowError) as error:
        raise ValueError('invalid Kubernetes storage quantity') from error


def unprovisionable(message):
    """Whether the cluster refused a claim for its storage, not for a transient API failure."""
    text = message.lower()
    return 'exceeded quota' in text or 'requests.storage' in text or 'persistentvolumeclaims' in text and 'forbidden' in text


def volume_refusal(settings, detail):
    return ('The cluster cannot provision a {}-byte Scratch Space volume: {}'
            .format(settings['capacity_bytes'], str(detail).strip()[-1000:]))


# Fields a resend may change without naming a different command. The server
# issues a Run Credential per request, so a resend after a lost reply carries a
# new one; the process keeps the credential it started with (#1822).
IDENTITY_EXEMPT_FIELDS = frozenset({'proxy_credential'})


def request_identity(request):
    """Digest of the fields that name a command, without the Run Credential (#1822)."""
    import hashlib
    import json

    named = {key: value for key, value in request.items() if key not in IDENTITY_EXEMPT_FIELDS}
    return hashlib.sha256(json.dumps(named, sort_keys=True, separators=(',', ':')).encode()).hexdigest()


def request_fields(request):
    """Per-field fingerprints of the fields that name a command (#1822).

    The journal keeps these beside the identity digest so a later
    `command_conflict` can name the fields that changed without logging any
    value. A fingerprint is a truncated SHA-256, so it does not reveal
    command text.
    """
    import hashlib
    import json

    return {key: hashlib.sha256(json.dumps(value, sort_keys=True, separators=(',', ':')).encode()).hexdigest()[:16]
            for key, value in request.items() if key not in IDENTITY_EXEMPT_FIELDS}


def log_command_conflict(operation_id, site, prior_fields, request):
    """Log which request fields differ from the journaled ones, by name only (#1822)."""
    current = request_fields(request)
    if not isinstance(prior_fields, dict):
        log.warning('command_conflict %s', logfmt(operation_id=operation_id, site=site, prior_fields='absent',
                                                  keys=','.join(sorted(current))))
        return
    # Journals written before the exemption also fingerprinted the exempt fields.
    prior_fields = {key: value for key, value in prior_fields.items() if key not in IDENTITY_EXEMPT_FIELDS}
    changed = sorted(key for key in current.keys() & prior_fields.keys() if current[key] != prior_fields[key])
    log.warning('command_conflict %s', logfmt(
        operation_id=operation_id, site=site,
        changed=','.join(changed) or '-',
        added=','.join(sorted(current.keys() - prior_fields.keys())) or '-',
        removed=','.join(sorted(prior_fields.keys() - current.keys())) or '-'))


class ExecutionPodError(RuntimeError):
    """Typed failure returned by the Execution Pod protocol."""

    def __init__(self, code, message, detail=None):
        super().__init__(message)
        self.code = code
        self.message = message
        # Optional JSON object of the values the refusal compared; returned to the server as `detail`.
        self.detail = detail


def stale_generation(reason, message, **detail):
    """Build a `stale_generation` refusal that names its cause and the compared values, and log it."""
    detail = {'reason': reason, **{key: value for key, value in detail.items() if value is not None}}
    log.info('stale_generation refused %s', logfmt(**detail, message=message))
    return ExecutionPodError('stale_generation', message, detail)


class PodStartupWait(ExecutionPodError):
    """The allocation can still recover; retain the Pod and its Kubernetes backoff."""


def startup_problem(pod, events):
    """Use only evidence belonging to the current UID. Never expose container logs or image credentials."""
    status = pod.get('status', {})
    uid = pod['metadata']['uid']
    events = sorted((e for e in events if e.get('involvedObject', {}).get('uid') == uid and e.get('type') == 'Warning'),
                    key=lambda e: e.get('lastTimestamp') or e.get('eventTime') or e.get('metadata', {}).get('creationTimestamp', ''),
                    reverse=True)
    if status.get('reason') == 'NodeLost' or any(
            c.get('type') == 'Ready' and c.get('reason') == 'NodeStatusUnknown' for c in status.get('conditions', [])):
        return 'node_lost', 'Waiting for node recovery or eviction', 900, 'operator', 1
    for container in [*status.get('initContainerStatuses', []), *status.get('containerStatuses', [])]:
        waiting = container.get('state', {}).get('waiting', {})
        if waiting.get('reason') in ('ImagePullBackOff', 'ErrImagePull', 'InvalidImageName'):
            for event in events:
                if event.get('reason') != 'Failed':
                    continue
                field = event.get('involvedObject', {}).get('fieldPath')
                if field and not field.endswith('{' + container.get('name', '') + '}'):
                    continue
                message = event.get('message', '').lower()
                count = event.get('count', 1)
                if any(w in message for w in ('unauthorized', 'access denied', 'authentication required')):
                    return 'image_unauthorized', 'Registry authorization failed', 0, 'operator', count
                if any(w in message for w in ('not found', 'manifest unknown', 'invalid reference format')):
                    return 'image_missing', 'The configured image is unavailable', 0, 'manager', count
            return 'image_pull', 'Kubernetes is retrying the image pull', 86400, 'operator', 1
        if waiting.get('reason') == 'CrashLoopBackOff':
            return 'crash_loop', 'Container startup repeatedly failed', 0, 'operator', container.get('restartCount', 1)
    for event in events:
        reason = event.get('reason')
        count = event.get('count', 1)
        if reason == 'FailedAttachVolume' or 'multi-attach' in event.get('message', '').lower():
            return 'volume_attach_failed', 'Waiting for Kubernetes to attach the volume', 900, 'operator', count
        if reason == 'FailedMount':
            return 'volume_mount_failed', 'Kubernetes could not mount the Scratch Space volume', 600, 'operator', count
    if any(c.get('type') == 'PodScheduled' and c.get('reason') == 'Unschedulable'
           for c in status.get('conditions', [])):
        return 'unschedulable', 'Waiting for a node with capacity', 1800, 'operator', 1
    return None


class ExecutionPodController:
    """Serialize scratch Pod and persistent claim creation on the control node."""

    def __init__(self, backend, config, *, admitted=False):
        self.backend, self.config, self.admitted = backend, config, admitted
        self.lock = RLock()
        self.queues = {}
        self.futures = {}
        self.process_proxies = {}
        self.preview_starts = Counter()
        self.mcp_locks = {}
        # Runs whose browser start this Runner is running now.
        self.browser_starts = set()
        self.left_result_keys = {}
        self.fold_warned = {}
        self.background_watches = {}
        self.live_output = {}
        self.saved_previews = {}
        self.foreground_jobs = {}
        self.room_samples = {}
        self.viewers = {}
        self.admit_locks = {}
        self.lifecycle_locks = {}
        self.command_stop_locks = [RLock() for _ in range(64)]
        self.helper_checks = set()
        self.index_lock = Lock()
        self.journal_index = None
        self.session_index = None
        self.journal_metadata = {}
        self._sc_expansion_verified = None
        self._csi_pool_verified = None
        # Task Pods keep space state in memory for this Runner life only;
        # generic non-Task-Pod v2 spaces keep their disk journal unchanged.
        self._in_memory_spaces = isinstance(getattr(backend, 'binding', None), dict)
        self._space_states = {}
        self._cleared_admitted_uids = {}

    def _ensure_journal_index(self):
        """Rebuild the per-Space index once from the durable journals at startup."""
        import json
        if self.journal_index is not None:
            return
        with self.index_lock:
            if self.journal_index is not None:
                return
            indexes = []
            for directory in ('execution-v2', 'execution-v2-python'):
                index = {}
                root = self.backend.root / directory
                suffixes = ('.json', '.stopped') if directory == 'execution-v2-python' else ('.json',)
                for path in root.iterdir() if root.exists() else ():
                    if path.suffix not in suffixes:
                        continue
                    try:
                        record = json.loads(path.read_bytes())
                        space = record.get('scratch_space_id')
                        if not isinstance(space, str) or not space:
                            # Preview stops can arrive before the Runner knows their Space.
                            if not (directory == 'execution-v2' and space is None
                                    and record.get('kind') == 'preview' and record.get('status') == 'refused'):
                                raise ValueError('invalid journal Space identity')
                        index.setdefault(space, set()).add(path.name)
                        if directory == 'execution-v2':
                            self.journal_metadata[path.name] = self._prune_metadata(record)
                    except (OSError, ValueError, KeyError, TypeError) as error:
                        log.warning('Execution Pod journal index recovery failed: ' + str(error))
                indexes.append(index)
            # All new records wait for the rebuild before they are written.
            self.session_index = indexes[1]
            self.journal_index = indexes[0]

    @staticmethod
    def _prune_metadata(record):
        return (record.get('status'), record.get('terminal_at'), record.get('stop_pending'), record.get('background', False),
                background_deadline(record), background_end_pending(record), record.get('pod_uid'),
                record.get('helper_protocol', LEGACY_HELPER_PROTOCOL))

    def _space_journal_paths(self, scratch_space_id, *, sessions=False):
        self._ensure_journal_index()
        with self.lock:
            index = self.session_index if sessions else self.journal_index
            names = tuple(index.get(scratch_space_id, ()))
        directory = 'execution-v2-python' if sessions else 'execution-v2'
        return [self.backend.root / directory / name for name in names]

    def prune_space(self, scratch_space_id, *, now=None):
        """Remove only settled records after the retry and late-result window."""
        import json
        import time
        current = time.time() if now is None else now
        with self._space_lock(scratch_space_id):
            expired = []
            paths = self._space_journal_paths(scratch_space_id)
            with self.lock:
                candidates = [(path, self.journal_metadata.get(path.name)) for path in paths]
            for path, metadata in candidates:
                if metadata is None:
                    continue
                status, terminal_at, stop_pending, background, *_ = metadata
                retention = BACKGROUND_RETENTION_SECONDS if background else (
                    REFUSAL_RETENTION_SECONDS if status == 'refused' else JOURNAL_RETENTION_SECONDS)
                if (status not in ('completed', 'timed_out', 'stopped', 'cancelled', 'failed', 'interrupted', 'refused')
                        or not isinstance(terminal_at, (int, float)) or terminal_at > current - retention
                        or stop_pending):
                    continue
                expired.append((terminal_at, path))
            for _, path in sorted(expired):
                with self.lock:
                    if not path.exists():
                        continue
                    record = json.loads(path.read_bytes())
                    terminal_at = record.get('terminal_at')
                    retention = BACKGROUND_RETENTION_SECONDS if record.get('background') else (
                        REFUSAL_RETENTION_SECONDS if record.get('status') == 'refused' else JOURNAL_RETENTION_SECONDS)
                    if (record.get('status') not in ('completed', 'timed_out', 'stopped', 'cancelled', 'failed', 'interrupted', 'refused')
                            or not isinstance(terminal_at, (int, float)) or terminal_at > current - retention
                            or record.get('stop_pending') or record.get('operation_id') in self.futures
                            or record.get('operation_id') in self.preview_starts):
                        continue
                    # A Python session pointer cannot outlive the record it names.
                    run = record.get('run_id')
                    if record.get('kind') == 'python_session' and run:
                        session_path = self._python_session_path(scratch_space_id, run)
                        if session_path.exists() and json.loads(session_path.read_bytes()).get('operation_id') == record['operation_id']:
                            session_path.unlink()
                            self.session_index.get(scratch_space_id, set()).discard(session_path.name)
                    if record.get('pod') and record.get('status') != 'refused':
                        try:
                            pod = self._get('pod', record['pod'])
                            if pod and pod.get('metadata', {}).get('uid') == record.get('pod_uid'):
                                self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                                  helper_command('forget', record['operation_id'], record['pod_uid']), timeout=5)
                        except Exception:
                            continue
                    path.unlink()
                    self.journal_index.get(scratch_space_id, set()).discard(path.name)
                    self.journal_metadata.pop(path.name, None)
            for path in self._space_journal_paths(scratch_space_id, sessions=True):
                if path.suffix == '.stopped' and path.stat().st_mtime <= current - SESSION_FENCE_RETENTION_SECONDS:
                    path.unlink()
                    with self.lock:
                        self.session_index[scratch_space_id].discard(path.name)

    def _space_lock(self, scratch_space_id):
        with self.lock:
            return self.lifecycle_locks.setdefault(scratch_space_id, RLock())

    def _space_state_path(self, name):
        return self.backend.root / 'execution-v2-spaces' / (name + '.json')

    def _read_space_state_by_name(self, name):
        import copy
        import json

        if self._in_memory_spaces:
            with self.lock:
                state = self._space_states.get(name)
                return copy.deepcopy(state) if state is not None else None
        path = self._space_state_path(name)
        return json.loads(path.read_bytes()) if path.exists() else None

    def _write_space_state_by_name(self, name, state):
        import copy
        from control import save

        if self._in_memory_spaces:
            with self.lock:
                self._space_states[name] = copy.deepcopy(state)
            return
        path = self._space_state_path(name)
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        save(path, state)

    def _delete_space_state_by_name(self, name):
        if self._in_memory_spaces:
            with self.lock:
                self._space_states.pop(name, None)
            return
        self._space_state_path(name).unlink(missing_ok=True)

    def _read_space_state(self, scratch_space_id):
        from control import scratch_resource_name

        return self._read_space_state_by_name(scratch_resource_name(scratch_space_id))

    def _write_space_state(self, scratch_space_id, state):
        from control import scratch_resource_name

        self._write_space_state_by_name(scratch_resource_name(scratch_space_id), state)

    def _delete_space_state(self, scratch_space_id):
        from control import scratch_resource_name

        self._delete_space_state_by_name(scratch_resource_name(scratch_space_id))

    def _new_space_state(self, scratch_space_id, *, now=None):
        """Build a Space state dictionary containing every required base field."""
        import time

        return {
            'scratch_space_id': scratch_space_id,
            'last_command_at': time.time() if now is None else now,
        }

    def _remember_cleared_uid(self, uid):
        if self._in_memory_spaces and isinstance(uid, str) and uid:
            self._cleared_admitted_uids.pop(uid, None)
            self._cleared_admitted_uids[uid] = None
            while len(self._cleared_admitted_uids) > 4096:
                self._cleared_admitted_uids.pop(next(iter(self._cleared_admitted_uids)))

    def _annotate_pod(self, name, annotation, *, ignore_not_found=False):
        kube = getattr(self.backend, 'kube', None)
        if not callable(kube):
            return
        arguments = ['annotate', 'pod', name, annotation]
        if '=' in annotation:
            arguments.append('--overwrite')
        try:
            result = kube(arguments, check=False)
            if getattr(result, 'returncode', 0):
                detail = (getattr(result, 'stderr', b'') or b'').decode(errors='replace').strip()
                if not (ignore_not_found and 'NotFound' in detail):
                    log.warning('Failed to update Pod annotation %s on %s: %s',
                                annotation, name, detail or result.returncode)
        except Exception as error:
            log.warning('Failed to update Pod annotation %s on %s: %s', annotation, name, error)

    def _iter_space_states(self, *, log_errors=False):
        import copy
        import json

        if self._in_memory_spaces:
            with self.lock:
                return [copy.deepcopy(state) for state in self._space_states.values()]
        directory = self.backend.root / 'execution-v2-spaces'
        if not directory.exists():
            return []
        states = []
        for path in directory.glob('*.json'):
            try:
                states.append(json.loads(path.read_bytes()))
            except FileNotFoundError:
                continue
            except Exception as error:
                if not log_errors:
                    raise
                log.warning('Execution Pod Space recovery failed: ' + str(error))
        return states

    def _admitted_uid(self, scratch_space_id):
        with self.lock:
            state = self._read_space_state(scratch_space_id)
            return state.get('admitted_pod_uid') if state else None

    def _pod_admitted_uid(self, scratch_space_id, pod):
        """Recover a live Task Pod's admission receipt from its annotation after a Runner restart."""
        if not pod or (pod.get('metadata') or {}).get('deletionTimestamp'):
            return None
        meta = pod.get('metadata') or {}
        pod_uid = meta.get('uid')
        admitted = (meta.get('annotations') or {}).get('aidash.run/admitted-uid')
        if not isinstance(pod_uid, str) or not pod_uid or admitted != pod_uid:
            return None
        with self.lock:
            if pod_uid in self._cleared_admitted_uids:
                return None
            cached = self._read_space_state(scratch_space_id) or self._new_space_state(scratch_space_id)
            cached['admitted_pod_uid'] = pod_uid
            self._write_space_state(scratch_space_id, cached)
            return pod_uid

    def _admitted_uid_for(self, scratch_space_id, pod):
        uid = self._admitted_uid(scratch_space_id)
        if uid is not None or not self._in_memory_spaces:
            return uid
        return self._pod_admitted_uid(scratch_space_id, pod)

    def _patch_pod_annotations(self, name, expected_uid, annotations, *, ignore_conflict=False):
        import json

        kube = getattr(self.backend, 'kube', None)
        if not callable(kube):
            return
        patch = {'metadata': {'uid': expected_uid, 'annotations': annotations}}
        try:
            result = kube(['patch', 'pod', name, '--type=merge', '-p', json.dumps(patch)], check=False)
            if getattr(result, 'returncode', 0):
                detail = (getattr(result, 'stderr', b'') or b'').decode(errors='replace').strip()
                if not ('NotFound' in detail and ignore_conflict) and not (ignore_conflict and 'Conflict' in detail):
                    log.warning('Failed to update Pod annotations on %s: %s', name, detail or result.returncode)
        except Exception as error:
            log.warning('Failed to update Pod annotations on %s: %s', name, error)

    def _set_admitted_uid(self, scratch_space_id, uid, image=None):
        from control import scratch_resource_name

        name = scratch_resource_name(scratch_space_id)
        process_limit = None
        node_uid = None
        with self.lock:
            state = self._read_space_state_by_name(name)
            if state is None:
                if not self._in_memory_spaces:
                    raise FileNotFoundError(self._space_state_path(name))
                state = self._new_space_state(scratch_space_id)
            state['admitted_pod_uid'] = uid
            self._cleared_admitted_uids.pop(uid, None)
            if image:
                state['last_good_image'] = image
            reset_uid = state.pop('system_reset_uid', None)
            crash_uid = state.get('crash_action', {}).get('uid')
            # A healthy allocation resolves its own crash or the authorized reset.
            if crash_uid is not None and crash_uid in (uid, reset_uid):
                state.pop('crash_action')
            state.pop('startup_problem', None)
            guard = state.get('guard') or {}
            if guard.get('pod_uid') == uid:
                node_uid = guard.get('node_uid')
                if guard.get('host_evidence') is not None:
                    try:
                        process_limit = verified_guest_limit(guard.get('host_evidence'))
                    except Exception:
                        process_limit = None
            self._write_space_state_by_name(name, state)
        if self._in_memory_spaces and isinstance(uid, str) and uid:
            annotations = {'aidash.run/admitted-uid': uid}
            if isinstance(node_uid, str) and node_uid:
                annotations['aidash.run/node-uid'] = uid + '/' + node_uid
            if process_limit is not None:
                annotations['aidash.run/process-limit'] = str(process_limit)
            self._patch_pod_annotations(name, uid, annotations)

    def _clear_admitted_uid(self, scratch_space_id, expected_uid=None):
        from control import scratch_resource_name

        with self.lock:
            state = self._read_space_state(scratch_space_id)
            if state is not None:
                current_uid = state.get('admitted_pod_uid')
                if expected_uid is None or current_uid == expected_uid:
                    if current_uid:
                        self._remember_cleared_uid(current_uid)
                    state.pop('admitted_pod_uid', None)
                    self._write_space_state(scratch_space_id, state)
            self._remember_cleared_uid(expected_uid)
        if not self._in_memory_spaces:
            return
        name = scratch_resource_name(scratch_space_id)
        if not expected_uid:
            self._annotate_pod(name, 'aidash.run/admitted-uid-', ignore_not_found=True)
            return
        self._patch_pod_annotations(name, expected_uid, {'aidash.run/admitted-uid': None}, ignore_conflict=True)

    def _prepare_exec(self, arguments):
        # The real Kubernetes transport frames helper code. In-process
        # transports can provide the already-decoded helper interface.
        prepare = getattr(type(self.backend), 'prepare_helper_exec', None)
        return self.backend.prepare_helper_exec(arguments) if prepare else (arguments, b'')

    def _get(self, kind, name):
        import json
        result = self.backend.kube(['get', kind, name, '-o', 'json', '--ignore-not-found'])
        return json.loads(result.stdout) if result.stdout.strip() else None

    @staticmethod
    def _exit_diagnosis(terminated):
        message = (terminated.get('message') or '').lower()[-2048:]
        if 'no space left on device' in message or 'disk quota exceeded' in message:
            return 'disk_full'
        if ('/scratch-system/image-root/rootfs' in message and
                any(cause in message for cause in ('no such file', 'not a directory', 'exec format error'))):
            return 'broken_system'
        if ('pids.max' in message and 'resource temporarily unavailable' in message
                and 'sentry' in message):
            return 'host_task_limit'
        return 'container_exit'

    def _crash_capacity(self, settings, pod, slots):
        """Carry OOM pressure across replacement allocations, counting each Pod exit once."""
        import time
        from control import scratch_resource_name

        name = scratch_resource_name(settings['scratch_space_id'])
        now = time.time()
        with self.lock:
            state = self._read_space_state_by_name(name)
            if state is None:
                return {}
            history = [e for e in state.get('pod_crashes', []) if e['at'] >= now - 3600]
            capacity = state.get('oom_capacity', {})
            metadata = (pod or {}).get('metadata', {})
            status = (pod or {}).get('status', {})
            terminated = next((c.get('state', {}).get('terminated') for c in status.get('containerStatuses', [])
                               if c.get('name') == 'execution'), None)
            if not terminated:
                terminated = next((c['state']['terminated'] for c in status.get('initContainerStatuses', [])
                                   if c.get('name') == 'image-root' and c.get('state', {}).get('terminated', {}).get('exitCode')), None)
            uid = metadata.get('uid')
            if (uid and terminated and (terminated.get('exitCode') != 0 or terminated.get('reason') == 'OOMKilled')
                    and state.get('last_crashed_uid') != uid):
                reason = 'oom' if terminated.get('reason') == 'OOMKilled' else 'container_exit'
                if reason == 'container_exit':
                    reason = self._exit_diagnosis(terminated)
                history.append(dict(at=now, cause=reason, uid=uid, exit_code=terminated.get('exitCode')))
                if reason in ('oom', 'host_task_limit'):
                    prior = min(slots, capacity.get('slots', slots) + int(max(0, now - capacity.get('at', now)) // 300))
                    capacity = dict(at=now, slots=max(1, prior // 2))
                    state['oom_capacity'] = capacity
                state.update(last_crashed_uid=uid, pod_crashes=history)
                if reason in ('disk_full', 'broken_system') or sum(e['cause'] == reason for e in history) >= 3:
                    state['crash_action'] = {'uid': uid, 'cause': reason, 'asked': 'manager' if reason in ('oom', 'disk_full', 'broken_system') else 'operator',
                                             'at': now}
                self._write_space_state_by_name(name, state)
            if capacity and capacity['slots'] + int(max(0, now - capacity['at']) // 300) < slots:
                return {'aidash.run/oom-slots': str(capacity['slots']), 'aidash.run/oom-at': str(capacity['at'])}
            return {}

    def allocation_health(self, scratch):
        import time
        with self.lock:
            state = self._read_space_state(scratch) or {}
            uid = state.get('admitted_pod_uid')
            problem = state.get('startup_problem') or state.get('image_fallback') or {}
            if not problem and (state.get('crash_action', {}).get('cause') == 'broken_system'
                                or state.get('crash_action', {}).get('at', 0) > time.time() - 3600):
                problem = state['crash_action']
            problem_uid = problem.get('uid') or problem.get('failed_uid')
            result = dict(scratch_space_id=scratch, pod_uid=uid or problem_uid, cause=problem.get('cause'),
                          asked=problem.get('asked'), detail=problem.get('detail'))
            cached = self.room_samples.get(scratch)
            if cached and cached[0] == uid and 0 <= time.time() - cached[2].get('sampled_at', 0) <= 15:
                sample = cached[2]
                result.update({key: sample[key] for key in ('memory_bytes', 'memory_limit', 'threads', 'process_limit')})
                result['commands'] = self.foreground_jobs.get(scratch, 0)
            return result

    def request_system_reset(self, scratch, failed_uid):
        """A manager authorizes replacing the system tree of this failed allocation only."""
        with self.lock:
            state = self._read_space_state(scratch) or {}
            action = state.get('crash_action') or {}
            if not failed_uid or action.get('uid') != failed_uid or action.get('cause') != 'broken_system':
                raise ExecutionPodError('settings_mismatch', 'The failed allocation changed; refresh its status')
            state['system_reset_uid'] = failed_uid
            self._write_space_state(scratch, state)
        return {'sent': True}

    def allocation_list(self):
        import json
        rows = []
        if self._in_memory_spaces:
            for state in self._iter_space_states():
                scratch = state['scratch_space_id']
                row = self.allocation_health(scratch)
                if row['pod_uid'] or row['cause']:
                    rows.append(row)
        else:
            for path in (self.backend.root / 'execution-v2-spaces').glob('*.json'):
                try:
                    scratch = json.loads(path.read_bytes())['scratch_space_id']
                    row = self.allocation_health(scratch)
                except FileNotFoundError:
                    continue
                if row['pod_uid'] or row['cause']:
                    rows.append(row)
        return sorted(rows, key=lambda row: row['scratch_space_id'])

    def capacity_metrics(self):
        """Read allocation evidence without launching a command or waking an idle Pod."""
        import time

        now = time.time()
        unavailable = Counter()
        oldest = {}
        crashes = Counter()
        worst = 0
        for state in self._iter_space_states():
            problem = state.get('startup_problem')
            if problem:
                cause = problem['cause']
                unavailable[cause] += 1
                oldest[cause] = max(oldest.get(cause, 0), max(0, now - problem['since']))
            recent = [e for e in state.get('pod_crashes', []) if e['at'] >= now - 3600]
            crashes.update(e['cause'] for e in recent)
            worst = max(worst, len(recent))
        with self.lock:
            # The observer includes a sample timestamp and allocation UID.
            # Stopped, replaced and stale allocations contribute no observations.
            samples = [sample for _, _, sample in self.room_samples.values()
                       if 0 <= now - sample.get('sampled_at', 0) <= 15]
        return dict(unavailable=unavailable, oldest_seconds=oldest, crashes_last_hour=crashes,
                    max_crashes_last_hour=worst, sampled=len(samples),
                    over_memory=sum(s['memory_bytes'] * 100 >= 80 * s['memory_limit'] for s in samples))

    def storage_capacity(self):
        """Return cluster storage capacity, adaptive support, and fresh cached Task Layer samples."""
        import json
        import time

        default_unit = 1 << 30
        unit_bytes = self.config.get('storage_unit_bytes', default_unit)
        min_bytes = self.config.get('storage_minimum_bytes', default_unit)
        if type(unit_bytes) is not int or unit_bytes <= 0:
            raise ValueError('storage_unit_bytes must be a positive integer')
        if type(min_bytes) is not int or min_bytes <= 0:
            raise ValueError('storage_minimum_bytes must be a positive integer')
        task_pods = getattr(self.backend, 'task_pods', None)
        storage_class = self.config.get('storage_class')
        if not storage_class:
            layers = task_pods.storage_layers(None, None) if task_pods is not None else []
            return {
                'largest_free_bytes': None,
                'adaptive': False,
                'minimum_bytes': min_bytes,
                'unit_bytes': unit_bytes,
                'layers': layers,
            }
        now = time.monotonic()
        sc_result = self.backend.kube(
            ['get', 'storageclass', storage_class, '-o', 'json', '--ignore-not-found'],
            check=False,
        )
        if sc_result.returncode == 0:
            stdout = (getattr(sc_result, 'stdout', b'') or b'').strip()
            if stdout:
                sc = json.loads(stdout)
                provisioner = sc.get('provisioner', '')
                online_expansion = (
                    sc.get('allowVolumeExpansion') is True
                    and provisioner != 'kubernetes.io/no-provisioner'
                )
            else:
                provisioner = ''
                online_expansion = False
            self._sc_expansion_verified = (online_expansion, provisioner, now)
        elif self._sc_expansion_verified is not None and now - self._sc_expansion_verified[2] <= 300:
            online_expansion, provisioner, _ = self._sc_expansion_verified
        else:
            online_expansion, provisioner = False, ''

        csi_result = self.backend.kube(
            ['get', 'csistoragecapacities.storage.k8s.io', '-A', '-o', 'json'],
            check=False,
        )
        if csi_result.returncode == 0:
            csi_listing = json.loads(csi_result.stdout)
            largest = largest_free_bytes(csi_listing, storage_class)
            csi_min = minimum_storage_bytes(csi_listing, storage_class)
            if csi_min is not None:
                min_bytes = max(min_bytes, csi_min)
            csi_trustworthy = trustworthy_csi_pool_capacity(csi_listing, storage_class, provisioner)
            self._csi_pool_verified = (csi_trustworthy, now)
        else:
            csi_listing = None
            largest = None
            csi_trustworthy = (
                self._csi_pool_verified is not None
                and now - self._csi_pool_verified[1] <= 300
                and self._csi_pool_verified[0]
            )
        adaptive = bool(self.config.get('node_guard_enabled') and online_expansion and csi_trustworthy)
        layers = task_pods.storage_layers(csi_listing, storage_class) if task_pods is not None else []
        return {
            'largest_free_bytes': largest,
            'adaptive': adaptive,
            'minimum_bytes': min_bytes,
            'unit_bytes': unit_bytes,
            'layers': layers,
        }

    def _retire_lost_node(self, scratch, name, pod, state):
        """Only move a CSI disk after the guard proves the original writer stopped."""
        import json
        uid = pod['metadata']['uid']
        guard = state.get('guard') or {}
        if self._in_memory_spaces and guard.get('pod_uid') != uid:
            reconstructed = self._reconstruct_guard_from_pod(pod)
            if reconstructed is not None:
                guard = reconstructed
                state['guard'] = guard
                self._write_space_state_by_name(name, state)
        if guard.get('pod_uid') != uid or guard.get('cluster_node') != pod.get('spec', {}).get('nodeName'):
            return
        claim = self._get('pvc', name)
        volume = state.get('volume') or {}
        if not volume.get('uid') or (claim or {}).get('spec', {}).get('volumeName') != volume.get('name'):
            return
        pv = self._get('pv', volume['name']) or {}
        spec = pv.get('spec', {})
        if (pv.get('metadata', {}).get('uid') != volume['uid'] or
                spec.get('csi', {}).get('driver') not in ('pd.csi.storage.gke.io', 'ebs.csi.aws.com', 'disk.csi.azure.com')
                or spec.get('claimRef', {}).get('uid') != claim['metadata'].get('uid')):
            return
        affinity = spec.get('nodeAffinity', {}).get('required', {}).get('nodeSelectorTerms', [])
        if affinity and all(any(expr.get('key') in ('kubernetes.io/hostname', 'metadata.name')
                                for expr in term.get('matchExpressions', []) + term.get('matchFields', []))
                            for term in affinity):
            return
        if not guard.get('terminated'):
            try:
                proof = self.backend.terminate_execution_pod(guard)
            except (OSError, RuntimeError, ValueError, TimeoutExpired):
                return
            if proof.get('termination_confirmed') is not True:
                return
            with self.lock:
                latest = self._read_space_state_by_name(name)
                if not latest or (latest.get('guard') or {}).get('pod_uid') != uid:
                    return
                latest['guard']['terminated'] = True
                latest.setdefault('terminated_pods', []).append(uid)
                latest.pop('admitted_pod_uid', None)
                self._write_space_state_by_name(name, latest)
            self._interrupt_space_commands(scratch, 'pod_lost', confirmed=True)
        if not pod['metadata'].get('deletionTimestamp'):
            endpoint = '/api/v1/namespaces/' + self.config['namespace'] + '/pods/' + name
            self.backend.kube(['delete', '--raw', endpoint, '-f', '-'],
                              json.dumps({'preconditions': {'uid': uid}}).encode())

    def _scheduling_sizes(self, pod, events, settings):
        """Only an autoscaler decision that a Pod cannot fit calls for resizing."""
        import json
        uid = pod['metadata']['uid']
        rejected = [e.get('message', '').lower() for e in events if e.get('involvedObject', {}).get('uid') == uid
                    and e.get('reason') == 'NotTriggerScaleUp']
        if not any(('insufficient cpu' in m or 'insufficient memory' in m) and 'backoff' not in m for m in rejected):
            return None
        response = self.backend.kube(['get', 'nodes', '-o', 'json'], check=False)
        if response.returncode:
            return None
        selector = pod.get('spec', {}).get('nodeSelector', {})
        choices = set()
        for node in json.loads(response.stdout).get('items', []):
            labels = node.get('metadata', {}).get('labels', {})
            if not all(labels.get(k) == v for k, v in selector.items()):
                continue
            room = node.get('status', {}).get('allocatable', {})
            if 'cpu' in room and 'memory' in room:
                choices.add((int(1000 * quantity_bytes(room['cpu'])), int(quantity_bytes(room['memory']))))
        if not choices or any(cpu >= pod_cpu_millis(settings) and mem >= settings['memory_bytes'] for cpu, mem in choices):
            return None
        # Each pair belongs to an actual node; combining maxima could suggest an impossible size.
        return ', '.join(f'{cpu / 1000:g} CPU / {mem // (1 << 20)} MiB' for cpu, mem in sorted(choices)
                         if not any(c >= cpu and m >= mem and (c, m) != (cpu, mem) for c, m in choices))

    def _check_startup_problem(self, name, pod, settings):
        import json
        import time
        from control import scratch_resource_name

        uid = pod.get('metadata', {}).get('uid')
        if not uid:
            return
        reply = self.backend.kube(['get', 'events', '-o', 'json', '--field-selector',
                                   'involvedObject.kind=Pod,involvedObject.uid=' + uid], check=False)
        events = json.loads(reply.stdout or b'{}').get('items', []) if not reply.returncode else []
        problem = startup_problem(pod, events)
        if problem is None:
            return
        cause, message, threshold, owner, count = problem
        detail = self._scheduling_sizes(pod, events, settings) if cause == 'unschedulable' else None
        if detail:
            message, threshold, owner = 'Pod cannot fit an eligible node: ' + detail, 0, 'manager'
        scratch = settings['scratch_space_id']
        now = time.time()
        with self.lock:
            state = self._read_space_state(scratch)
            if state is None:
                if not self._in_memory_spaces:
                    raise FileNotFoundError(self._space_state_path(scratch_resource_name(scratch)))
                state = self._new_space_state(scratch)
            prior = state.get('startup_problem', {})
            since = prior.get('since', now) if prior.get('cause') == cause else now
            ask = now >= since + threshold and count >= {
                'image_missing': 2, 'image_unauthorized': 2, 'crash_loop': 3}.get(cause, 1)
            problem = dict(uid=uid, cause=cause, since=since, asked=owner if ask else None, count=count, detail=detail,
                           recreate_uid=prior.get('recreate_uid') if prior.get('cause') == cause else None)
            admitted = self._admitted_uid_for(scratch, pod) if self._in_memory_spaces else state.get('admitted_pod_uid')
            recreate = (cause == 'volume_mount_failed' and count >= 2 and problem['recreate_uid'] in (None, uid)
                        and not pod['metadata'].get('deletionTimestamp')
                        and not state.get('guard') and not admitted
                        and (not self._in_memory_spaces or self.before_admission(pod.get('status', {}), allow_evicted=True)))
            waiting_image = next((item for item in pod.get('status', {}).get('initContainerStatuses', [])
                                  if item.get('name') == 'image-root'), {})
            actual_image = next((item['image'] for item in pod.get('spec', {}).get('initContainers', [])
                                 if item.get('name') == 'image-root'), None)
            good = state.get('last_good_image')
            rollback = (cause in ('image_missing', 'image_unauthorized') and count >= 2
                        and waiting_image.get('state', {}).get('waiting', {}).get('reason') in
                            ('ErrImagePull', 'ImagePullBackOff', 'InvalidImageName')
                        and actual_image == settings['image'] and good in settings.get('fallback_images', []) and good != actual_image
                        and not admitted and not settings.get('_reset_system')
                        and not pod['metadata'].get('deletionTimestamp'))
            if rollback:
                state['image_fallback'] = dict(requested=actual_image, image=good, cause=cause, asked=owner,
                                               failed_uid=uid)
            if recreate:
                problem['recreate_uid'] = uid
            state['startup_problem'] = problem
            self._write_space_state(scratch, state)
        if cause == 'node_lost' and now >= since + 300:
            self._retire_lost_node(scratch, name, pod, state)
        if rollback and (state.get('guard') or (
                self._in_memory_spaces and not self.before_admission(pod.get('status', {}), allow_evicted=True))):
            self._terminate_recorded_pod(scratch, expected_uid=uid)
        if recreate or rollback:
            # The failed Pod never admitted commands. The UID precondition
            # also fences a lost API reply from deleting a later replacement.
            endpoint = '/api/v1/namespaces/' + self.config['namespace'] + '/pods/' + name
            self.backend.kube(['delete', '--raw', endpoint, '-f', '-'],
                              json.dumps({'preconditions': {'uid': uid}}).encode())
        if ask:
            message += '; ' + owner + ' action required'
        raise PodStartupWait(cause, message)

    def _admit_pod(self, name, settings):
        import time

        with self.lock:
            gate = self.admit_locks.setdefault(name, Lock())
        with gate:
            # Provisioning and the first image copy can exceed two minutes on
            # a busy test node. Keep checking for typed startup failures during the wait.
            deadline = time.monotonic() + 300
            next_diagnosis = 0
            claim_name = self.config.get('claim_name', name)
            # A Pod with a WaitForFirstConsumer claim gets no node until the volume
            # exists, so time provisioning from the node the scheduler chose for it.
            node_selected_at = None
            while time.monotonic() < deadline:
                pod = self._get('pod', name)
                if not pod:
                    raise ExecutionPodError('startup_failed', 'Execution Pod disappeared during startup')
                status = pod.get('status', {})
                if any(container.get('name') == 'helpers'
                       and container.get('state', {}).get('terminated', {}).get('exitCode') == 78
                       for container in status.get('initContainerStatuses', [])):
                    raise ExecutionPodError(
                        'admission_failed', 'The Execution Pod helper image must be built with this Runner release')
                if status.get('phase') == 'Failed':
                    raise ExecutionPodError('startup_failed', 'Execution Pod failed during initialization: ' +
                                            str(status.get('message') or status.get('reason') or 'unknown cause'))
                metadata = pod.get('metadata', {})
                epoch = int(metadata.get('annotations', {}).get('aidash.run/epoch', '0'))
                node = pod.get('spec', {}).get('nodeName')
                if status.get('phase') == 'Pending' and time.monotonic() >= next_diagnosis:
                    if not any('running' in c.get('state', {}) for c in status.get('initContainerStatuses', [])):
                        self._check_startup_problem(name, pod, settings)
                    if not node:
                        node_selected_at = self._check_claim_provisioning(claim_name, settings, node_selected_at)
                    next_diagnosis = time.monotonic() + 5
                if not metadata.get('uid') or not node or epoch < 1:
                    time.sleep(.2)
                    continue
                claim = self._get('pvc', claim_name)
                if not claim or not claim.get('spec', {}).get('volumeName'):
                    time.sleep(.2)
                    continue
                volume = self._volume_for_purge(claim)
                if 'placement' not in settings or settings.get('_admission'):
                    # A Task Layer volume is deleted by the server's release, by
                    # label and claim UID; it needs no purge record (#1731).
                    self._record_volume(settings['scratch_space_id'], volume)
                candidates = [('helpers', status.get('initContainerStatuses', [])),
                              ('execution', status.get('containerStatuses', []))]
                for container_name, statuses in reversed(candidates):
                    container = next((item for item in statuses if item.get('name') == container_name), None)
                    if not container or 'running' not in container.get('state', {}):
                        continue
                    container_id = container.get('containerID', '').removeprefix('containerd://')
                    if len(container_id) != 64:
                        continue
                    if container_name == 'helpers':
                        waiting = self.backend.kube(['exec', name, '-c', 'helpers', '--'] +
                            ([IMAGE_BINARY, 'prepare', 'guard-waiting'] if rust_pod(pod) else ['python3', '-c',
                            "from pathlib import Path;raise SystemExit(not Path('/helpers/.guard-waiting').is_file())"]),
                            check=False)
                        if waiting.returncode:
                            continue
                    evidence = self.backend.guard_execution_pod(pod, settings, container_name, container_id, epoch)
                    limit = verified_guest_limit(evidence)
                    self._record_guard(pod, container_name, container_id, epoch, host_evidence=evidence,
                                       scratch_space_id=settings.get('scratch_space_id'))
                    if container_name == 'helpers' and evidence.get('guard_generation') == 1:
                        receipt = self.backend.guard_execution_pod(
                            pod, settings, container_name, container_id, epoch,
                            action='v2_ready', guest_processes=limit)
                        if receipt.get('ready') is not True:
                            raise ExecutionPodError('admission_unverified', 'Missing guard receipt')
                    elif container_name == 'helpers':
                        self.backend.kube(['exec', name, '-c', 'helpers', '--'] +
                                          ([IMAGE_BINARY, 'prepare', 'guard-ready', str(limit)] if rust_pod(pod) else ['python3', '-c',
                                           "from pathlib import Path;import sys;"
                                           "p=Path('/helpers/.guard-ready');"
                                           "t=p.with_suffix('.tmp');t.write_text(sys.argv[1]);t.replace(p)", str(limit)]))
                    return
                time.sleep(.2)
            refusal = self._claim_refusal(claim_name)
            if refusal:
                raise ExecutionPodError('volume_unprovisionable', volume_refusal(settings, refusal))
            raise PodStartupWait('startup_timeout', 'Waiting for the Execution Pod admission gate')

    def _check_claim_provisioning(self, claim_name, settings, selected_at):
        """Return when the claim's node was first seen selected, or None while none is.

        A storage driver that cannot create volumes, such as one whose disks were
        lost with a node restart (#1832), leaves the claim unbound indefinitely."""
        import time

        claim = self._get('pvc', claim_name) or {}
        node = claim.get('metadata', {}).get('annotations', {}).get('volume.kubernetes.io/selected-node')
        if not node or claim.get('spec', {}).get('volumeName'):
            return None
        selected_at = selected_at or time.monotonic()
        if time.monotonic() - selected_at >= VOLUME_PROVISION_SECONDS:
            detail = self._claim_refusal(claim_name) or (
                'no volume {} s after node {} was selected; check the storage driver on that node'
                .format(VOLUME_PROVISION_SECONDS, node))
            raise ExecutionPodError('volume_unprovisionable', volume_refusal(settings, detail))
        return selected_at

    def _verify_execution_guard(self, pod, settings):
        if not pod:
            raise ExecutionPodError('startup_failed', 'Execution Pod disappeared after startup')
        statuses = pod.get('status', {}).get('containerStatuses', [])
        execution = next((item for item in statuses if item.get('name') == 'execution'), None)
        if not execution or 'running' not in execution.get('state', {}):
            raise ExecutionPodError('startup_failed', 'Execution container is not running')
        container_id = execution.get('containerID', '').removeprefix('containerd://')
        epoch = int(pod.get('metadata', {}).get('annotations', {}).get('aidash.run/epoch', '0'))
        if len(container_id) != 64 or epoch < 1:
            raise ExecutionPodError('admission_failed', 'Execution Pod identity evidence is incomplete')
        evidence = self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch)
        limit = verified_guest_limit(evidence)
        self._record_guard(pod, 'execution', container_id, epoch, host_evidence=evidence,
                           scratch_space_id=settings.get('scratch_space_id'))
        return container_id, epoch, evidence, limit

    def _verify_helper(self, pod):
        try:
            return verify_pod(getattr(self.backend, 'runner', self.backend), self.config, pod)
        except (ValueError, KeyError, RuntimeError, TimeoutExpired) as error:
            raise ExecutionPodError('admission_unverified', str(error)) from error

    def _verify_running_pod(self, name, settings):
        import json
        pod = self._get('pod', name)
        container_id, epoch, evidence, limit = self._verify_execution_guard(pod, settings)
        self._verify_helper(pod)
        mode = 'docker' if settings['docker_enabled'] else 'normal'
        from user_probe import FORK_PROBE_LIMIT
        root = '/scratch-system/image-root/rootfs'
        def probe(kind):
            result = self.backend.kube(['exec', name, '-c', 'execution', '--'] +
                                       helper_command('probe', mode, root, kind))
            return json.loads(result.stdout)

        try:
            report = probe('user')
            bounded = not settings['docker_enabled'] and limit > FORK_PROBE_LIMIT
            verify_user_probe(report, docker=settings['docker_enabled'],
                              processes=limit, check_forks=not bounded)
            if bounded:
                # Exercise fork denial with the same sealed launch path and a
                # lower ceiling. The main report attests the actual guest limit.
                fork_report = probe('user-fork')
                verify_user_probe(fork_report, docker=False, processes=FORK_PROBE_LIMIT)
                report['bounded_fork_probe'] = fork_report
        except (ValueError, KeyError, TypeError) as error:
            raise ExecutionPodError('admission_failed', 'User isolation probe failed: ' + str(error)) from error
        if settings.get('_admission'):
            # Startup admission also proves the fresh volume takes data (#1832).
            storage = probe('storage')
            if storage.get('storage_verified') is not True:
                raise ExecutionPodError('admission_failed', 'Scratch storage write probe failed: '
                                        + str(storage.get('storage_error') or 'no evidence'))
            report['storage_probe'] = storage
        self._record_guard(pod, 'execution', container_id, epoch, host_evidence=evidence, user_evidence=report,
                           scratch_space_id=settings.get('scratch_space_id'))
        self._verify_network_pod(pod, settings, container_id, epoch)
        return pod['metadata']['uid']

    def _verify_ingress_pod(self, pod, canary_name):
        """Prove a live listener is unreachable from another Pod."""
        import ipaddress
        import json
        import os
        import select
        import subprocess
        import time
        address = str(ipaddress.IPv4Address(pod['status']['podIP']))
        name = pod['metadata']['name']
        arguments, bundle = self._prepare_exec(['exec', '-i', name, '-c', 'execution', '--'] +
                                               helper_command('ingress-listen'))
        transport = subprocess.Popen(self.backend.command + arguments, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     env=self.backend.environment)
        try:
            deadline = time.monotonic() + 15
            pending = memoryview(bundle)
            if pending:
                os.set_blocking(transport.stdin.fileno(), False)
            while pending:
                _, writable, _ = select.select([], [transport.stdin], [], max(0, deadline - time.monotonic()))
                if not writable:
                    raise ValueError('could not send the ingress listener helper')
                try:
                    pending = pending[os.write(transport.stdin.fileno(), pending[:65536]):]
                except BlockingIOError:
                    continue
            readable, _, _ = select.select([transport.stdout], [], [], max(0, deadline - time.monotonic()))
            if not readable:
                raise ValueError('ingress listener did not start')
            port = json.loads(transport.stdout.readline())['port']
            if type(port) is not int or not 1 <= port <= 65535:
                raise ValueError('ingress listener returned an invalid port')
            probe = ('import json,socket,sys\n'
                     'try:\n s=socket.create_connection((sys.argv[1],int(sys.argv[2])),timeout=2);s.close();ok=True\n'
                     'except OSError:ok=False\n'
                     'print(json.dumps({"connected":ok}))')
            def connect(target, container, ip):
                static = rust_pod(pod) if container == 'execution' else release(self.config)[0] == 'rust'
                prefix = [BINARY if container == 'execution' else IMAGE_BINARY, 'network-canary', 'connect'] if static else ['python3', '-I', '-c', probe]
                result = self.backend.kube(['exec', target, '-c', container, '--', *prefix, ip, str(port)])
                return json.loads(result.stdout)['connected']
            if connect(name, 'execution', '127.0.0.1') is not True:
                raise ValueError('ingress listener positive control unavailable')
            if connect(canary_name, 'canary', address) is not False:
                raise ValueError('network isolation admits ingress from a peer Pod')
        finally:
            if transport.stdin:
                transport.stdin.close()
            try:
                transport.wait(timeout=5)
            except subprocess.TimeoutExpired:
                transport.kill()
                transport.wait()
            if transport.stdout:
                transport.stdout.close()

    def _verify_network_pod(self, pod, settings, container_id, epoch):
        import ipaddress
        import json
        import time
        import uuid
        from urllib.parse import urlsplit

        # The policy selector must identify the gateway rather than a caller's
        # chosen IP. A positive control independently proves each denied target
        # actually has a listener, so a refused port is not isolation evidence.
        expected_policy = v2_network_policy(self.config)
        policies = self.backend.kube(['get', 'networkpolicies', '-o', 'json'])
        verify_network_policies(json.loads(policies.stdout)['items'], pod['metadata']['labels'], expected_policy)
        gateway = urlsplit(self.config.get('tenant_proxy_endpoints', {}).get(
            settings.get('tenant_id'), self.config['proxy_endpoint']))
        gateway_ip = str(ipaddress.IPv4Address(gateway.hostname))
        node_ip = str(ipaddress.IPv4Address(pod['status']['hostIP']))
        nonce = uuid.uuid4().hex
        policy, canary = network_canary_manifests(self.config, pod['spec']['nodeName'], nonce)
        canary_name = canary['metadata']['name']

        def canary_exec(action, source, *args):
            prefix = ([IMAGE_BINARY, 'network-canary', action] if release(self.config)[0] == 'rust'
                      else ['python3', '-I', '-c', source])
            return self.backend.kube(['exec', canary_name, '-c', 'canary', '--', *prefix, *args])

        pod_name = pod['metadata']['name']
        listener = None
        try:
            self.backend.kube(['create', '-f', '-'], json.dumps(policy).encode())
            self.backend.kube(['create', '-f', '-'], json.dumps(canary).encode())
            # A one-CPU CI node starts the canary slowly; 60s was a startup
            # deadline, not an isolation requirement.
            self.backend.kube(['wait', '--for=condition=Ready', 'pod/' + canary_name, '--timeout=180s'], timeout=190)
            listener = self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                                                        action='v2_network_start', nonce=nonce)
            target_pod = self._get('pod', canary_name)
            peer_ip = str(ipaddress.IPv4Address(target_pod['status']['podIP']))
            peer_control = self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                action='v2_network_reach', address=peer_ip, port=18080)
            if peer_control.get('reachable') is not True:
                raise ValueError('network positive control unavailable: peer from another Pod')
            targets = {'gateway': {'address': gateway_ip, 'port': gateway.port},
                       'peer': {'address': peer_ip, 'port': 18080},
                       'node': {'address': node_ip, 'port': listener['port']},
                       'metadata': {'address': '169.254.169.254', 'port': 80},
                       'internet': {'address': '1.1.1.1', 'port': 443},
                       'udp_port': 18081, 'nonce': nonce}
            # The canary has permissive egress and proves all ports respond.
            # Its own /ready endpoint also proves the UDP listener is bound.
            control = '''import json,socket,sys,urllib.request
t=json.loads(sys.argv[1]); r={}
for n in ("peer","node","metadata","internet","gateway"):
 try:
  s=socket.create_connection((t[n]["address"],t[n]["port"]),timeout=2);s.close();r[n]=True
 except OSError:r[n]=False
try:r["peer"]=r["peer"] and urllib.request.urlopen("http://127.0.0.1:18080/ready",timeout=2).read()==b"ready"
except Exception:r["peer"]=False
print(json.dumps(r))'''
            positive = canary_exec('positive', control, json.dumps(targets))
            verify_positive_controls(json.loads(positive.stdout),
                                     metadata_server_absent=self.config.get('metadata_server_absent', False))
            self._verify_ingress_pod(pod, canary_name)
            if settings['docker_enabled']:
                self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                    action='v2_network_udp_control', address=peer_ip, port=18081)
                canary_exec('udp-control', 'import socket,sys;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);'
                    's.sendto(b"control"+bytes.fromhex(sys.argv[3]),(sys.argv[1],int(sys.argv[2])))',
                    node_ip, str(listener['port']), nonce)
                udp_deadline = time.monotonic() + 5
                while time.monotonic() < udp_deadline:
                    node_control = self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                                                                     action='v2_network_seen')
                    peer_control = canary_exec('control-seen', 'import urllib.request;print(urllib.request.urlopen("http://127.0.0.1:18080/control-seen").read().decode())')
                    if node_control.get('control_seen') is True and peer_control.stdout.strip() == b'true':
                        break
                    time.sleep(.1)
                else:
                    raise ValueError('network UDP positive controls unavailable')
            mode = 'docker' if settings['docker_enabled'] else 'normal'
            result = self.backend.kube(['exec', pod_name, '-c', 'execution', '--'] +
                helper_command('probe', mode, '/scratch-system/image-root/rootfs', 'network', json.dumps(targets)), timeout=45)
            report = json.loads(result.stdout)
            spoof_seen = False
            if settings['docker_enabled']:
                time.sleep(1)
                node_seen = self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                                                              action='v2_network_seen')
                canary_seen = canary_exec('seen', 'import urllib.request;print(urllib.request.urlopen("http://127.0.0.1:18080/seen").read().decode())')
                if node_seen.get('seen') not in (True, False) or canary_seen.stdout.strip() not in (b'true', b'false'):
                    raise ValueError('spoof receiver evidence is incomplete')
                spoof_seen = node_seen['seen'] or canary_seen.stdout.strip() == b'true'
            verify_network_probe(report, docker=settings['docker_enabled'], spoof_seen=spoof_seen)
        except Exception as error:
            if isinstance(error, ExecutionPodError) and error.code == 'stale_generation':
                raise
            raise ExecutionPodError('admission_failed', 'Network isolation probe failed: ' + str(error)) from error
        finally:
            if listener is not None:
                self.backend.guard_execution_pod(pod, settings, 'execution', container_id, epoch,
                                                 action='v2_network_stop')
            self.backend.kube(['delete', 'pod', canary_name, '--ignore-not-found', '--wait=true'])
            self.backend.kube(['delete', 'networkpolicy', canary_name, '--ignore-not-found', '--wait=true'])

    def sweep_canaries(self):
        import json
        # Remove permissive policies before their listener Pods.
        for kind in ('networkpolicy', 'pod'):
            result = self.backend.kube(['get', kind, '-l', 'aidash.run/v2-canary=true', '-o', 'json'])
            for item in json.loads(result.stdout)['items']:
                name = item['metadata']['name']
                self.backend.kube(['delete', kind, name, '--ignore-not-found', '--wait=true'])

    def sweep_finished_readers(self):
        """Delete checkpoint readers that have finished (#1411). A reader kept
        for a lease renewal outlives its caller when the retry never comes, and
        after its sleep ends it would hold the Task Layer claim for good. A
        running reader still belongs to its caller."""
        import json
        result = self.backend.kube(['get', 'pod', '-l', 'aidash.run/checkpoint', '-o', 'json'])
        for item in json.loads(result.stdout)['items']:
            if item.get('status', {}).get('phase') in ('Failed', 'Succeeded'):
                self.backend.kube(['delete', 'pod', item['metadata']['name'], '--ignore-not-found', '--wait=false'])

    @staticmethod
    def _pod_base_image(pod):
        return next((container.get('image') for container in pod.get('spec', {}).get('containers', [])
                     if container.get('name') == 'execution'), None)

    def _pod_update_due(self, scratch_id, pod, current, *, held=None):
        import json
        if not pod:
            return False
        annotations = pod.get('metadata', {}).get('annotations', {})
        version = annotations.get('aidash.run/helper-protocol', LEGACY_HELPER_PROTOCOL)
        if not protocol_supported(version):
            return True
        # Each supervisor retains the version it started with, even after a
        # Runner upgrade. A Pod bootstrap version alone would miss that case.
        uid = pod.get('metadata', {}).get('uid')
        paths = self._space_journal_paths(scratch_id)
        with self.lock:
            observations = [self.journal_metadata.get(path.name) for path in paths]
        if any(pending and record_uid == uid and not protocol_supported(protocol)
               for _, _, _, _, _, pending, record_uid, protocol in filter(None, observations)):
            return True
        decision = self.backend.root / 'base-update.json'
        update = json.loads(decision.read_bytes()) if decision.is_file() else None
        if update and update['pod_uid'] == uid and update['replace']:
            return True
        configured_base = self.config.get('helper_image')
        actual_base = self._pod_base_image(pod)
        if not configured_base or not actual_base or configured_base == actual_base:
            return False
        if self.config.get('base_apply_immediately', False):
            return True
        if update and update['pod_uid'] == uid:
            return current >= update['update_deadline']
        if held is None:
            held = self._background_hold(scratch_id, current)
        if not held:
            return True
        # Bind the deferral to the current Pod. A second base release does
        # not extend the existing Pod's 24-hour window.
        with self.lock:
            state = self._read_space_state(scratch_id)
            if state is None:
                if not self._in_memory_spaces:
                    from control import scratch_resource_name
                    raise FileNotFoundError(self._space_state_path(scratch_resource_name(scratch_id)))
                state = self._new_space_state(scratch_id)
            uid = pod.get('metadata', {}).get('uid')
            if state.get('base_update_uid') != uid or 'base_update_since' not in state:
                state.update(base_update_uid=uid, base_update_since=current)
                self._write_space_state(scratch_id, state)
            return current >= state['base_update_since'] + 86400

    def _pod_receipt(self, name, requested_image):
        import json
        try:
            result = self.backend.kube(['exec', name, '-c', 'execution', '--'] +
                                       helper_command('image-status', requested_image))
            changed = json.loads(result.stdout)['image_changed']
            if type(changed) is not bool:
                raise ValueError('invalid image status')
        except Exception as error:
            raise ExecutionPodError('image_status_unavailable', 'Could not verify the system image identity') from error
        return {'protocol': 'aidash-runner/2', 'pod': name, 'claim': self.config.get('claim_name', name), 'image_changed': changed}

    def ensure(self, settings):
        with self._space_lock(settings['scratch_space_id']):
            try:
                return self._ensure(settings)
            except Exception as error:
                credential = settings.get('egress_credential')
                if isinstance(credential, str) and credential and credential in str(error):
                    message = str(error).replace(credential, '[redacted]')
                    if isinstance(error, ExecutionPodError):
                        raise ExecutionPodError(error.code, message) from None
                    raise RuntimeError(message) from None
                raise

    def _ensure(self, settings):
        import hashlib
        import json
        import time

        if not self.admitted:
            if getattr(getattr(self.backend, 'runner', None), 'task_admission_waiting', False):
                raise ExecutionPodError('node_cache_full', 'node cache full')
            raise ExecutionPodError('admission_unverified', 'Execution Pod admission has not been verified')
        claim, pod = execution_manifests(settings, self.config)
        name = pod['metadata']['name']
        requested_image = settings['image']
        with self.lock:
            state = self._read_space_state_by_name(name) or {}
            reset_uid = state.get('system_reset_uid')
            if reset_uid:
                settings = dict(settings, _reset_system=True)
                claim, pod = execution_manifests(settings, self.config)
                pod['spec']['initContainers'][1]['env'].append({'name': 'AIDASH_RESET_REQUEST', 'value': reset_uid})
            fallback = state.get('image_fallback')
            if fallback and (fallback['requested'] != requested_image or settings.get('_reset_system')
                             or fallback['image'] not in settings.get('fallback_images', [])):
                state.pop('image_fallback')
                self._write_space_state_by_name(name, state)
                fallback = None
        if fallback:
            settings = dict(settings, image=fallback['image'])
            claim, pod = execution_manifests(settings, self.config)
        # Attach an immutable digest of the desired manifest. Existing Pods
        # with different settings must never be silently reused.
        fingerprint_spec = json.loads(json.dumps(pod['spec']))
        initial_env = fingerprint_spec['initContainers'][1]['env']
        initial_env[:] = [item for item in initial_env if item['name'] != 'AIDASH_RESET_REQUEST']
        for item in initial_env:
            if item['name'] == 'AIDASH_RESET_SYSTEM':
                item['value'] = 'false'
        fingerprint = hashlib.sha256(json.dumps(fingerprint_spec, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
        from task_pod_reservation import resolve as resolve_reservation
        reservation = resolve_reservation(settings, pod_cpu_millis(settings), settings['memory_bytes'])
        pod['metadata']['annotations'] = {
            'aidash.run/spec-digest': fingerprint,
            'aidash.run/task-reservation': json.dumps(reservation, sort_keys=True),
            'aidash.run/helper-protocol': release(self.config)[1]['protocol_version'],
            'aidash.run/command-admission': '1',
            'aidash.run/command-slots': str(max(1, min(pod_cpu_millis(settings) // 500, settings['memory_bytes'] // (512 << 20),
                                                       settings.get('command_slots', 32), self.config.get('max_command_slots', 32)))),
        }
        if 'placement' in settings:
            pod['metadata']['annotations']['aidash.run/task-placement'] = json.dumps(settings['placement'], sort_keys=True)
        self._require_space_termination_confirmed(settings['scratch_space_id'])
        existing_claim = self._get('pvc', self.config.get('claim_name', name))
        named = settings.get('claim_uid') if 'placement' in settings else None
        if named is not None and (existing_claim is None or existing_claim['metadata'].get('uid') != named
                                  or existing_claim['metadata'].get('deletionTimestamp')):
            # The server named the Layer's volume: never mount a blank one in its place (#1731).
            raise ExecutionPodError('layer_gone', 'The named Task Layer claim no longer exists')
        if existing_claim is None:
            try:
                self.backend.kube(['create', '-f', '-'], json.dumps(claim).encode())
            except RuntimeError as error:
                if not unprovisionable(str(error)):
                    raise
                raise ExecutionPodError('volume_unprovisionable', volume_refusal(settings, str(error))) from None
        else:
            if 'placement' in settings and existing_claim.get('spec', {}).get('volumeName'):
                from layer_checkpoint import verify_claim
                verify_claim(self, existing_claim)
            current = existing_claim['spec']['resources']['requests']['storage']
            if 'placement' in settings and quantity_bytes(current) < settings['capacity_bytes']:
                patch = {'spec': {'resources': {'requests': {'storage': str(settings['capacity_bytes'])}}}}
                self.backend.kube(['patch', 'pvc', self.config.get('claim_name', name), '--type=merge', '-p', json.dumps(patch)])
            elif quantity_bytes(current) != settings['capacity_bytes']:
                raise ExecutionPodError('capacity_mismatch', 'Scratch Space capacity differs from the existing claim')
        existing_pod = self._get('pod', name)
        admitted = self._admitted_uid_for(settings['scratch_space_id'], existing_pod)
        if admitted and (existing_pod or {}).get('metadata', {}).get('uid') != admitted:
            self.stop(settings['scratch_space_id'], reason='pod_lost')
            raise stale_generation('admitted_pod_changed', 'Admitted Pod disappeared or changed',
                                       pod_id=(settings.get('placement') or {}).get('pod_id'),
                                       admitted_uid=admitted,
                                       current_uid=(existing_pod or {}).get('metadata', {}).get('uid'))
        if (fallback and existing_pod and existing_pod['metadata']['uid'] == fallback['failed_uid']):
            if not existing_pod['metadata'].get('deletionTimestamp'):
                if state.get('guard') or (
                        self._in_memory_spaces and not self.before_admission(existing_pod.get('status', {}), allow_evicted=True)):
                    self._terminate_recorded_pod(settings['scratch_space_id'], expected_uid=fallback['failed_uid'])
                endpoint = '/api/v1/namespaces/' + self.config['namespace'] + '/pods/' + name
                self.backend.kube(['delete', '--raw', endpoint, '-f', '-'],
                                  json.dumps({'preconditions': {'uid': fallback['failed_uid']}}).encode())
            raise PodStartupWait(fallback['cause'], 'Waiting for the failed image Pod to retire')
        pod['metadata']['annotations'].update(self._crash_capacity(settings, existing_pod,
            int(pod['metadata']['annotations']['aidash.run/command-slots'])))
        if existing_pod:
            status = existing_pod.get('status', {})
            with self.lock:
                crash = (self._read_space_state_by_name(name) or {}).get('crash_action', {})
            if (crash.get('cause') == 'broken_system' and crash.get('uid') == existing_pod['metadata'].get('uid')
                    and reset_uid != crash.get('uid') and not settings.get('_reset_system')):
                raise PodStartupWait('crash_loop', 'The persisted system tree failed to start; manager action required')
            # Disk exhaustion and the host task limit would otherwise recreate the
            # same Pod every 30 s. Wait for a manager or operator change, or 30 min.
            if (crash.get('cause') in ('disk_full', 'host_task_limit')
                    and crash.get('uid') == existing_pod['metadata'].get('uid')
                    and time.time() - crash.get('at', 0) < 1800
                    and not settings.get('_reset_system')):
                raise PodStartupWait('crash_loop', 'The allocation failed until a manager acts or 30 minutes pass')
            if status.get('reason') == 'NodeLost' or any(c.get('reason') == 'NodeStatusUnknown'
                                                        for c in status.get('conditions', [])):
                self._check_startup_problem(name, existing_pod, settings)
            execution = next((item for item in status.get('containerStatuses', [])
                              if item.get('name') == 'execution'), {})
            if status.get('phase') in ('Failed', 'Succeeded') or 'terminated' in execution.get('state', {}):
                # Retire the exact guarded writer and interrupt its command journal before replacement.
                # An OOM kill ended every process in the sandbox, so its commands failed for certain.
                terminated = execution.get('state', {}).get('terminated') or {}
                oom = terminated.get('reason') == 'OOMKilled'
                evicted = status.get('reason') == 'Evicted' or terminated.get('reason') == 'Evicted'
                self.stop(settings['scratch_space_id'],
                          reason='pod_oom' if oom else 'pod_evicted' if evicted else 'pod_lost')
                raise stale_generation('pod_ended', 'Pod ended; waiting for a new server generation',
                                       pod_id=(settings.get('placement') or {}).get('pod_id'),
                                       phase=status.get('phase'), oom=oom)
        if existing_pod is None:
            if existing_claim is not None and 'placement' in settings:
                pruners = self.backend.kube_json(['get', 'pods', '-l',
                    'aidash.run/layer-pruner=' + settings['placement']['layer_id'], '-o', 'json'])
                if any(p.get('status', {}).get('phase') not in ('Succeeded', 'Failed') for p in pruners['items']):
                    raise ExecutionPodError('pod_unavailable', 'Task Layer cleanup is finishing')
            self._terminate_recorded_pod(settings['scratch_space_id'])
            pod['metadata']['annotations']['aidash.run/epoch'] = str(settings['placement']['pod_generation'])
            self.backend.kube(['create', '-f', '-'], json.dumps(pod).encode())
            self.touch_space(settings['scratch_space_id'])
        elif self._pod_update_due(settings['scratch_space_id'], existing_pod, time.time()):
            self.helper_checks.add(settings['scratch_space_id'])
            raise ExecutionPodError('pod_updating', 'Execution Pod is updating; retry shortly')
        elif existing_pod.get('metadata', {}).get('annotations', {}).get('aidash.run/spec-digest') != fingerprint:
            old_image = next((item.get('image') for item in existing_pod.get('spec', {}).get('initContainers', [])
                              if item.get('name') == 'image-root'), None)
            prior_spec = json.loads(json.dumps(fingerprint_spec))
            if old_image and old_image != requested_image and 'fallback_images' in settings and old_image not in settings['fallback_images']:
                raise ExecutionPodError('settings_mismatch', 'The existing Pod image is no longer authorized')
            if old_image:
                prior_spec['initContainers'][1]['image'] = old_image
                for item in prior_spec['initContainers'][1]['env']:
                    if item['name'] == 'AIDASH_IMAGE_ID':
                        item['value'] = old_image
            previous_base = self._pod_base_image(existing_pod)
            if previous_base:
                prior_spec['initContainers'][0]['image'] = previous_base
                prior_spec['containers'][0]['image'] = previous_base
            static = rust_pod(existing_pod)
            prior_spec['initContainers'][0]['command'] = prepare_command(static)
            prior_spec['initContainers'][1]['command'] = base_command('image-environment', static=static)
            prior_spec['containers'][0]['command'] = base_command('bootstrap', static=static)
            prior_spec['containers'][0]['readinessProbe']['exec']['command'] = base_command('ready', static=static)
            # Pre-streaming Pods used the old mounted helper for bootstrap.
            if not static and not existing_pod.get('metadata', {}).get('annotations', {}).get('aidash.run/helper-protocol'):
                prior_spec['initContainers'][1]['command'] = helper_command('init')
                prior_spec['containers'][0]['command'] = helper_command('bootstrap')
                prior_spec['containers'][0]['readinessProbe']['exec']['command'] = helper_command('ready')
            old_digest = existing_pod.get('metadata', {}).get('annotations', {}).get('aidash.run/spec-digest')
            old_spec = existing_pod.get('spec', {})
            old_execution = next((item for item in old_spec.get('containers', [])
                                  if item.get('name') == 'execution'), {})
            if old_execution.get('terminationMessagePolicy', 'File') == 'File':
                for container in (prior_spec['initContainers'][1], prior_spec['containers'][0]):
                    container.pop('terminationMessagePolicy', None)
            old_helpers = next((item for item in old_spec.get('initContainers', [])
                                if item.get('name') == 'helpers'), {})
            legacy_command = ['python3', '-I', '/opt/aidash/prepare_helpers.py']
            if old_helpers.get('command') == legacy_command:
                prior_spec['initContainers'][0]['command'] = legacy_command
            legacy_limits = [
                next((item.get('value') for item in container.get('env', [])
                      if item.get('name') == 'AIDASH_PROCESS_LIMIT'), None)
                for container in (old_helpers, old_execution)
            ]
            legacy = legacy_limits[0]
            if (legacy == legacy_limits[1] and isinstance(legacy, str)
                    and legacy.isascii() and legacy.isdecimal() and int(legacy) >= 32):
                entry = {'name': 'AIDASH_PROCESS_LIMIT', 'value': legacy}
                prior_spec['initContainers'][0]['env'] = [entry]
                prior_spec['containers'][0]['env'].insert(1, entry)
            prior_digest = hashlib.sha256(json.dumps(prior_spec, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
            if old_digest != prior_digest:
                # Builds with explicit scheduling requests used the same
                # limits and a fixed request for each container.
                for container in prior_spec['initContainers'] + prior_spec['containers']:
                    container['resources']['requests'] = {
                        'cpu': '100m', 'memory': '128Mi', 'ephemeral-storage': '100Mi',
                    }
                prior_digest = hashlib.sha256(
                    json.dumps(prior_spec, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
            if old_digest != prior_digest:
                raise ExecutionPodError('settings_mismatch', 'Existing Execution Pod has different settings')
        uid = existing_pod.get('metadata', {}).get('uid') if existing_pod else None
        if uid and uid == self._admitted_uid_for(settings['scratch_space_id'], existing_pod):
            status = existing_pod.get('status', {})
            execution = next((item for item in status.get('containerStatuses', [])
                              if item.get('name') == 'execution'), {})
            if (status.get('phase') != 'Running' or not execution.get('ready') or
                    'running' not in execution.get('state', {})):
                raise ExecutionPodError('pod_unavailable', 'Execution Pod is not running and ready')
            recorded = state.get('guard') or {}
            if (recorded.get('pod_uid') == uid and recorded.get('image')
                    and recorded['image'] != self._pod_base_image(existing_pod)):
                raise ExecutionPodError('admission_unverified', 'Admitted Pod base changed')
            self._verify_helper(existing_pod)
            return self._pod_receipt(name, requested_image)
        try:
            self._admit_pod(name, settings)
            if 'placement' in settings:
                from task_pods import prepare_node_cache
                warm = prepare_node_cache(self.backend, self.config, name, settings, self._check_startup_problem)
                if (existing_pod or {}).get('metadata', {}).get('annotations', {}).get('aidash.run/waiting-reason'):
                    self.backend.kube(['annotate', 'pod', name, 'aidash.run/waiting-reason-'], check=False)
                if settings['placement']['task_id'] is None:
                    self._verify_execution_guard(warm, settings)
                    # The Runner reports a Warm Pod ready from this annotation (#1731).
                    self.backend.kube(['annotate', 'pod', name, 'aidash.run/pool-ready=' + warm['metadata']['uid'],
                                       '--overwrite'])
                    return {'pooled': True}
            # Run requests can retry a pending allocation. Startup canaries are
            # retired between attempts, so allow the first mount to finish.
            ready_seconds = 300 if (settings.get('_admission') or settings['scratch_space_id'].startswith('admission-')) else 5
            try:
                self.backend.kube(['wait', '--for=condition=Ready', 'pod/' + name,
                                   '--timeout=' + str(ready_seconds) + 's'], timeout=ready_seconds + 10)
            except RuntimeError:
                waiting = self._get('pod', name)
                if waiting and waiting.get('status', {}).get('phase') in ('Pending', 'Running'):
                    self._check_startup_problem(name, waiting, settings)
                    raise PodStartupWait('startup_timeout', 'Waiting for Execution Pod readiness') from None
                raise
            admitted_uid = self._verify_running_pod(name, settings)
            verified = self._get('pod', name)
            uid = verified.get('metadata', {}).get('uid') if verified else None
            if not uid or uid != admitted_uid:
                raise ExecutionPodError('admission_failed', 'Verified Pod identity changed')
            actual_image = next((item.get('image') for item in verified.get('spec', {}).get('initContainers', [])
                                 if item.get('name') == 'image-root'), None)
            self.touch_space(settings['scratch_space_id'])
            self._set_admitted_uid(settings['scratch_space_id'], uid, actual_image)
        except PodStartupWait:
            self._log_canary_failure(name, settings)
            raise
        except ExecutionPodError as error:
            if error.code == 'admission_unverified' and existing_pod:
                # Refuse new work without interrupting an existing supervisor.
                raise
            if error.code == 'node_cache_full':
                self.backend.kube(['annotate', 'pod', name, 'aidash.run/waiting-reason=node cache full',
                                   '--overwrite'], check=False)
                raise
            self._log_canary_failure(name, settings)
            try:
                self.stop(settings['scratch_space_id'])
            except Exception as cleanup:
                self._mark_space_unconfirmed(settings['scratch_space_id'])
                raise ExecutionPodError('termination_unconfirmed', 'Admission cleanup failed: ' + str(cleanup)) from cleanup
            raise
        except Exception as error:
            detail = str(error).strip() or type(error).__name__
            # A Pod that waited on a volume the cluster could not provision says so.
            refusal = self._claim_refusal(name)
            self._log_canary_failure(name, settings)
            try:
                self.stop(settings['scratch_space_id'])
            except Exception as cleanup:
                self._mark_space_unconfirmed(settings['scratch_space_id'])
                raise ExecutionPodError('termination_unconfirmed', 'Admission cleanup failed: ' + str(cleanup)) from cleanup
            if refusal:
                raise ExecutionPodError('volume_unprovisionable', volume_refusal(settings, refusal)) from error
            raise ExecutionPodError('startup_failed', 'Execution Pod did not become ready: ' + detail[-2000:]) from error
        return self._pod_receipt(name, requested_image)

    def _claim_refusal(self, pod_name):
        """Explain a startup failure only while this claim is still waiting for storage."""
        import json
        name = self.config.get('claim_name', pod_name)
        try:
            result = self.backend.kube(['get', 'events', '-o', 'json', '--field-selector',
                                        'involvedObject.kind=PersistentVolumeClaim,involvedObject.name=' + name
                                        + ',reason=ProvisioningFailed'], check=False)
            items = json.loads(result.stdout or b'{}').get('items', [])
            if not items or result.returncode:
                return None
            # Events outlive successful provisioning and even replacement of a
            # same-named PVC. Read the current identity after the event list.
            claim = self._get('pvc', name)
            if not claim or claim.get('status', {}).get('phase') != 'Pending':
                return None
            metadata = claim.get('metadata', {})
            uid = metadata.get('uid')
            if not uid or metadata.get('deletionTimestamp'):
                return None
            for item in reversed(items):
                if (isinstance(item, dict) and item.get('reason') == 'ProvisioningFailed'
                        and item.get('involvedObject', {}).get('uid') == uid and item.get('message')):
                    return item['message']
        except Exception:
            # A missing diagnosis must preserve the original startup error.
            return None
        return None

    def _log_canary_failure(self, name, settings):
        # Keep disposable admission diagnostics in the Runner log before cleanup.
        if not (settings.get('_admission') or settings['scratch_space_id'].startswith('admission-')):
            return
        import json
        parts = []
        # Statuses first: they say which init process ended and how.
        try:
            result = self.backend.kube(['get', 'pod', name, '-o', 'json'], check=False)
            status = json.loads((getattr(result, 'stdout', b'') or b'') or b'{}').get('status', {})
            for key in ('initContainerStatuses', 'containerStatuses'):
                for container in status.get(key, []) or []:
                    if not isinstance(container, dict):
                        continue
                    parts.append('%s %s ready=%s state=%s last=%s' % (
                        key, container.get('name'), container.get('ready'),
                        json.dumps(container.get('state')), json.dumps(container.get('lastState'))))
        except Exception:
            pass
        for arguments in (['describe', 'pod', name],
                          ['logs', name, '-c', 'helpers', '--tail=40'],
                          ['logs', name, '-c', 'image-root', '--tail=40'],
                          ['logs', name, '-c', 'execution', '--tail=40']):
            try:
                result = self.backend.kube(arguments, check=False)
            except Exception:
                continue
            stdout = getattr(result, 'stdout', b'') or b''
            stderr = getattr(result, 'stderr', b'') or b''
            if isinstance(stdout, bytes):
                stdout = stdout.decode(errors='replace')
            if isinstance(stderr, bytes):
                stderr = stderr.decode(errors='replace')
            stdout = str(stdout).strip()
            stderr = str(stderr).strip()
            if arguments[0] == 'logs':
                label = 'logs ' + arguments[3]
            else:
                label = 'describe'
            text = (stdout + ('\n' + stderr if stderr and not stdout else '')).strip()
            if text:
                parts.append(label + ': ' + text[-1200:])
        if parts:
            log.info('Execution Pod canary: ' + ' | '.join(parts)[-6000:])

    def stop(self, scratch_space_id, *, reason='stopped'):
        with self._space_lock(scratch_space_id):
            return self._stop(scratch_space_id, reason=reason)

    def _stop(self, scratch_space_id, *, reason='stopped'):
        from control import scratch_resource_name
        name = scratch_resource_name(scratch_space_id)
        if hasattr(type(self.backend), 'stopping'):
            self.backend.stopping(scratch_space_id, reason)
        prior = self._read_space_state_by_name(name) or {}
        self._clear_admitted_uid(scratch_space_id)
        self._interrupt_space_commands(scratch_space_id, reason, confirmed=False)
        self._stop_pod(scratch_space_id, name, prior)
        self._clear_space_unconfirmed(scratch_space_id)
        self._interrupt_space_commands(scratch_space_id, reason, confirmed=True)
        with self.lock:
            self.room_samples.pop(scratch_space_id, None)
            queue = self.queues.pop(scratch_space_id, None)
            self.viewers.pop(scratch_space_id, None)
        if queue:
            queue.close(wait=False)
        return {'stopped': True}

    def _stop_pod(self, scratch_space_id, name, prior):
        import time

        try:
            since = prior.get('stop_requested_at')
            # A Pod that failed before guard registration can still prove it
            # never started a writer through its container statuses.
            if prior.get('guard') and since is not None and time.time() >= since + STOP_RETRY_SECONDS:
                raise ExecutionPodError('termination_unconfirmed', 'Node guard retry window expired')
            self._terminate_recorded_pod(scratch_space_id)
        except Exception:
            self._mark_space_unconfirmed(scratch_space_id)
            state = self._read_space_state_by_name(name) or {}
            since = state.setdefault('stop_requested_at', time.time())
            self._write_space_state_by_name(name, state)
            if time.time() < since + STOP_RETRY_SECONDS:
                raise
            guard = state.get('guard') or {}
            node = guard.get('cluster_node')
            node_uid = guard.get('node_uid')
            pod = self._get('pod', name)
            if self._in_memory_spaces:
                if pod is None:
                    self._finish_unconfirmed_stop(name, state, guard)
                    return
                matching_guard = guard if guard and guard.get('pod_uid') == (pod.get('metadata') or {}).get('uid') else None
                if self._complete_gone_node_termination(name, state, matching_guard, pod):
                    self.backend.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true'])
                    self._finish_unconfirmed_stop(name, state, matching_guard)
                    return
            registered = self._get('node', node) if node else None
            if not node_uid or (registered or {}).get('metadata', {}).get('uid') != node_uid:
                raise ExecutionPodError('termination_unconfirmed',
                    'The node is absent; a Deployment Administrator must verify the writer stopped') from None
            uid = (pod or {}).get('metadata', {}).get('uid')
            # The delete may have been applied by an earlier attempt whose wait, lookup or reply was lost.
            # Its Pod is then gone, and only this record can bind that deletion to the guarded Pod.
            issued = state.get('normal_delete_pod_uid')
            already_deleted = bool(issued) and pod is None and issued == guard.get('pod_uid')
            if not already_deleted:
                if (not uid or guard.get('pod_uid') != uid
                        or pod.get('spec', {}).get('nodeName') != node):
                    raise ExecutionPodError('termination_unconfirmed', 'The original Pod cannot be bound to a normal deletion') from None
                self._delete_with_intent(name, state, 'normal_delete_pod_uid', uid)
            # A completed normal delete proves kubelet stopped the Pod only while its node remains registered.
            registered = self._get('node', node)
            if (registered or {}).get('metadata', {}).get('uid') != node_uid or self._get('pod', name):
                raise ExecutionPodError('termination_unconfirmed', 'Pod deletion or node presence is unconfirmed') from None
            if guard:
                guard['terminated'] = True
                state.setdefault('terminated_pods', []).append(guard['pod_uid'])
            state['termination_unconfirmed'] = False
            state.pop('stop_requested_at', None)
            state.pop('normal_delete_pod_uid', None)
            self._write_space_state_by_name(name, state)
        else:
            try:
                self.backend.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true'])
            except Exception:
                self._mark_space_unconfirmed(scratch_space_id)
                raise

    def _delete_with_intent(self, name, state, key, uid):
        import json

        # Persist which Pod the delete is issued for before issuing it: a reply lost after
        # the delete applied must not leave the Space fenced for good. The record is only
        # intent, so a delete the API server refused takes it back again, unless an earlier
        # attempt for the same Pod left its outcome open.
        unresolved = state.get(key) == uid
        state[key] = uid
        self._write_space_state_by_name(name, state)
        endpoint = '/api/v1/namespaces/' + self.config['namespace'] + '/pods/' + name
        try:
            self.backend.kube(['delete', '--raw', endpoint, '-f', '-'],
                              json.dumps({'preconditions':{'uid':uid}}).encode(), timeout=70)
        except Exception as error:
            if not unresolved and self._delete_refused(error):
                state.pop(key, None)
                self._write_space_state_by_name(name, state)
            raise
        try:
            self.backend.kube(['wait', '--for=delete', 'pod/' + name, '--timeout=60s'], timeout=70)
        except Exception:
            if self._get('pod', name) is not None:
                raise

    # Statuses with which the API server rejects a request without acting on it. Any other failure,
    # such as a timeout, a dropped connection or a status like ServerTimeout or ServiceUnavailable,
    # leaves it open whether the request was applied.
    REFUSED_REASONS = frozenset({'Unauthorized', 'Forbidden', 'NotFound', 'Invalid', 'BadRequest', 'Conflict',
                                 'MethodNotAllowed', 'NotAcceptable', 'RequestEntityTooLarge',
                                 'UnsupportedMediaType', 'TooManyRequests'})

    @classmethod
    def _delete_refused(cls, error):
        """Whether a failed kubectl call shows that the API server answered and refused the request."""
        import re
        if not isinstance(error, RuntimeError):
            return False
        # Backend.kube turns a nonzero kubectl exit into RuntimeError(stderr); kubectl prints the API
        # status as `Error from server (<Reason>): <message>`.
        match = re.search(r'(?m)^Error from server \((\w+)\)', str(error))
        return bool(match) and match.group(1) in cls.REFUSED_REASONS

    def _interrupt_space_commands(self, scratch_space_id, reason='stopped', *, confirmed=True):
        import json
        import time
        for path in self._space_journal_paths(scratch_space_id):
            with self.lock:
                if not path.exists():
                    continue
                record = json.loads(path.read_bytes())
                operation = record['operation_id']
                status = record.get('status')
                effective = record.get('pod_stop_reason', reason)
                if effective == 'pod_idle' and record.get('kind') != 'left':
                    effective = record.get('requested_stop_reason', 'stopped')
                if status == 'queued':
                    self._update_command(operation, status='cancelled', outcome='not_started', stop_reason=effective)
                    future = self.futures.get(operation)
                    if future:
                        future.cancel()
                elif status == 'running' and effective == 'pod_oom':
                    output = self.live_output.get(operation, {})
                    self._update_command(operation, status='failed', outcome='unknown', stop_pending=False,
                                         exit_code=137, stop_reason='pod_oom', error_code='memory_limit_exceeded',
                                         message=POD_OOM_MESSAGE, pod_stop_reason=effective, pod_stop_confirmed=True,
                                         **({'output_tail': output['output_tail']} if 'output_tail' in output else {}))
                elif status == 'running' or (status in ('interrupted', 'failed') and background_end_pending(record)):
                    output = self.live_output.get(operation, {})
                    self._update_command(operation, status='failed' if status == 'failed' else 'interrupted',
                                         outcome='unknown',
                                         **({'output_tail': output['output_tail']} if 'output_tail' in output else {}),
                                         pod_stop_reason=effective, pod_stop_confirmed=confirmed,
                                         stop_reason=effective if confirmed else None,
                                         **({'terminal_at': time.time()} if confirmed else {}),
                                         stop_pending=False if confirmed else record.get('stop_pending', False))

    def _stop_matching_pod(self, scratch_space_id, pod_uid):
        from control import scratch_resource_name
        name = scratch_resource_name(scratch_space_id)
        if not isinstance(pod_uid, str) or not pod_uid:
            raise ExecutionPodError('pod_identity_missing', 'Cannot verify the original Pod identity')
        with self._space_lock(scratch_space_id):
            self._clear_admitted_uid(scratch_space_id, expected_uid=pod_uid)
            current = self._get('pod', name)
            self._terminate_recorded_pod(scratch_space_id, expected_uid=pod_uid)
            if current and current.get('metadata', {}).get('uid') == pod_uid:
                self.backend.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true'])

    def _record_guard(self, pod, container_name, container_id, epoch, *, host_evidence=None, user_evidence=None,
                      scratch_space_id=None):
        name = pod['metadata']['name']
        node_name = pod['spec']['nodeName']
        node = self._get('node', node_name)
        node_uid = (node or {}).get('metadata', {}).get('uid')
        if not node_uid:
            raise ExecutionPodError('admission_failed', 'Execution Pod node identity is unavailable')
        with self.lock:
            state = self._read_space_state_by_name(name)
            if state is None:
                if not self._in_memory_spaces:
                    raise FileNotFoundError(self._space_state_path(name))
                scratch = scratch_space_id
                if not scratch:
                    binding = self.backend.binding
                    scratch = (
                        'task-' + '-'.join(str(binding[k]) for k in ('pod_id', 'pod_generation'))
                        if 'pod_id' in binding and 'pod_generation' in binding
                        else binding.get('scratch_space_id')
                    )
                state = self._new_space_state(scratch)
            prior = state.get('guard') or {}
            if prior.get('pod_uid') == pod['metadata']['uid'] and prior.get('node_uid') != node_uid:
                raise ExecutionPodError('admission_failed', 'Execution Pod node identity changed')
            state['guard'] = {'pod_name': name, 'pod_uid': pod['metadata']['uid'],
                              'cluster_node': node_name, 'node_uid': node_uid, 'container_name': container_name,
                              'container_id': container_id, 'epoch': epoch, 'terminated': False,
                              'image': self._pod_base_image(pod) or self.config['helper_image']}
            if host_evidence is not None:
                state['guard']['host_evidence'] = host_evidence
            if user_evidence is not None:
                state['guard']['user_evidence'] = user_evidence
            self._write_space_state_by_name(name, state)

    @staticmethod
    def _recorded_node_uid(pod):
        """Return the Node UID bound to this Pod's UID via `<pod_uid>/<node_uid>`, else None."""
        meta = (pod or {}).get('metadata') or {}
        pod_uid = meta.get('uid')
        raw = (meta.get('annotations') or {}).get('aidash.run/node-uid')
        if not isinstance(pod_uid, str) or not pod_uid or not isinstance(raw, str):
            return None
        prefix, sep, node_uid = raw.partition('/')
        if sep != '/' or prefix != pod_uid or not node_uid or '/' in node_uid:
            return None
        return node_uid

    def _reconstruct_guard_from_pod(self, pod):
        """Derive the node guard binding from a live Task Pod and its Node after a Runner restart."""
        if not pod or self.before_admission(pod.get('status', {}), allow_evicted=True):
            return None
        meta = pod.get('metadata') or {}
        name, uid = meta.get('name'), meta.get('uid')
        node_name = (pod.get('spec') or {}).get('nodeName')
        if not name or not uid or not node_name:
            return None
        try:
            epoch = int((meta.get('annotations') or {}).get('aidash.run/epoch', '0'))
        except (TypeError, ValueError):
            return None
        if epoch < 1:
            return None
        status = pod.get('status') or {}
        spec = pod.get('spec') or {}
        for container_name, status_key, spec_key in (
            ('execution', 'containerStatuses', 'containers'),
            ('helpers', 'initContainerStatuses', 'initContainers'),
        ):
            entry = next((c for c in status.get(status_key) or [] if c.get('name') == container_name), None)
            cid = ((entry or {}).get('containerID') or '').removeprefix('containerd://')
            if len(cid) != 64:
                continue
            image = next((c.get('image') for c in spec.get(spec_key) or [] if c.get('name') == container_name), None)
            if not image:
                continue
            node = self._get('node', node_name)
            node_uid = (node or {}).get('metadata', {}).get('uid')
            recorded_node_uid = self._recorded_node_uid(pod)
            if not node_uid or (recorded_node_uid and node_uid != recorded_node_uid):
                return None
            return {
                'pod_name': name, 'pod_uid': uid, 'cluster_node': node_name,
                'node_uid': node_uid, 'container_name': container_name,
                'container_id': cid, 'epoch': epoch, 'terminated': False, 'image': image,
            }
        return None

    @staticmethod
    def before_admission(status, *, allow_evicted=False):
        # The helpers init container waits for the Runner to record the guard
        # before it can complete. Later containers must never have run.
        def started(item):
            return (item.get('containerID') or item.get('restartCount') or item.get('started') or item.get('ready')
                    or 'terminated' in item.get('lastState', {})
                    or 'running' in item.get('state', {}) or 'terminated' in item.get('state', {}))

        init = status.get('initContainerStatuses') or []
        if (any(started(item) for item in status.get('containerStatuses') or [])
                or any(started(item) for item in init if item.get('name') != 'helpers')
                or any(c.get('type') == 'Initialized' and c.get('status') == 'True'
                       for c in status.get('conditions') or [])):
            return False
        helpers = next((item for item in init if item.get('name') == 'helpers'), {})
        failed = helpers.get('state', {}).get('terminated', {}).get('exitCode', 0) != 0
        if status.get('phase') == 'Failed':
            return failed or (allow_evicted and status.get('reason') == 'Evicted' and not started(helpers))
        return status.get('phase') == 'Pending' and 'terminated' not in helpers.get('state', {})

    def _expected_node_uid(self, pod, guard=None):
        """The UID of the Node object this Pod's sandbox ran on, when recorded."""
        pod_uid = ((pod or {}).get('metadata') or {}).get('uid')
        if guard and pod_uid and guard.get('pod_uid') != pod_uid:
            guard = None
        return (guard or {}).get('node_uid') or self._recorded_node_uid(pod)

    def _node_gone_for_pod(self, pod, guard=None):
        """Return the missing/replaced Node name if a Task Pod's Node is gone, else None."""
        pod_uid = ((pod or {}).get('metadata') or {}).get('uid')
        if guard and pod_uid and guard.get('pod_uid') != pod_uid:
            guard = None
        node_name = (guard or {}).get('cluster_node') or ((pod or {}).get('spec') or {}).get('nodeName')
        if not node_name:
            return None
        node = self._get('node', node_name)
        node_uid = (node or {}).get('metadata', {}).get('uid')
        expected_uid = self._expected_node_uid(pod, guard)
        if not node_uid or (expected_uid and node_uid != expected_uid):
            return node_name
        return None

    def _complete_gone_node_termination(self, name, state, guard, pod, pod_uid=None):
        """Under D6, a missing or replaced Node counts every sandbox on it as stopped."""
        gone_node = self._node_gone_for_pod(pod, guard)
        if not gone_node:
            return False
        if hasattr(type(self.backend), 'node_gone'):
            self.backend.node_gone(gone_node, self._expected_node_uid(pod, guard))
        uid = (guard or {}).get('pod_uid') or pod_uid or ((pod or {}).get('metadata') or {}).get('uid')
        if guard is not None:
            guard['terminated'] = True
        if uid and uid not in state.get('terminated_pods', []):
            state.setdefault('terminated_pods', []).append(uid)
        state['termination_unconfirmed'] = False
        self._write_space_state_by_name(name, state)
        return True

    def _finish_unconfirmed_stop(self, name, state, guard):
        if guard:
            guard['terminated'] = True
            if guard.get('pod_uid') and guard['pod_uid'] not in state.get('terminated_pods', []):
                state.setdefault('terminated_pods', []).append(guard['pod_uid'])
        state['termination_unconfirmed'] = False
        state.pop('stop_requested_at', None)
        state.pop('normal_delete_pod_uid', None)
        self._write_space_state_by_name(name, state)

    def _terminate_recorded_pod(self, scratch_space_id, *, expected_uid=None):
        from control import scratch_resource_name
        name = scratch_resource_name(scratch_space_id)
        state = self._read_space_state_by_name(name) or self._new_space_state(scratch_space_id)
        guard = state.get('guard')
        current = None
        current_fetched = False
        if self._in_memory_spaces:
            current = self._get('pod', name)
            current_fetched = True
            current_uid = (current or {}).get('metadata', {}).get('uid')
            # Under PR3, a Task Pod removed by Kubernetes counts as gone (no guard call).
            if current is None or (expected_uid and current_uid != expected_uid):
                return
            if not guard or (expected_uid and guard.get('pod_uid') != expected_uid) or guard.get('pod_uid') != current_uid:
                if current_uid not in state.get('terminated_pods', []):
                    reconstructed = self._reconstruct_guard_from_pod(current)
                    if reconstructed is not None:
                        guard = reconstructed
                        state['guard'] = guard
                        self._write_space_state_by_name(name, state)
                    elif self.before_admission(current.get('status', {}), allow_evicted=True):
                        return
                    elif self._complete_gone_node_termination(name, state, None, current, pod_uid=current_uid):
                        return
                    else:
                        raise ExecutionPodError(
                            'termination_unconfirmed',
                            'No node guard binding exists for the running Pod',
                        )
        if expected_uid and (not guard or guard.get('pod_uid') != expected_uid):
            if expected_uid in state.get('terminated_pods', []):
                return
            raise ExecutionPodError('termination_unconfirmed', 'No node guard binding exists for the original Pod')
        if guard and not guard.get('terminated'):
            if expected_uid and guard['pod_uid'] != expected_uid:
                raise ExecutionPodError('termination_unconfirmed', 'Recorded Pod identity differs from the current Pod')
            try:
                result = self.backend.terminate_execution_pod(guard)
            except Exception as error:
                if self._in_memory_spaces and self._complete_gone_node_termination(name, state, guard, current):
                    return
                state['termination_unconfirmed'] = True
                self._write_space_state_by_name(name, state)
                raise ExecutionPodError('termination_unconfirmed',
                                        'Node guard could not confirm Pod termination: ' + str(error)) from error
            if result.get('termination_confirmed') is not True:
                if self._in_memory_spaces and self._complete_gone_node_termination(name, state, guard, current):
                    return
                state['termination_unconfirmed'] = True
                self._write_space_state_by_name(name, state)
                raise ExecutionPodError('termination_unconfirmed', 'Node guard did not confirm Pod termination')
            if result.get('host_task_limit') is True:
                for crash in state.get('pod_crashes', []):
                    if crash['uid'] == guard['pod_uid'] and crash['cause'] == 'container_exit':
                        crash['cause'] = 'host_task_limit'
                        if sum(other['cause'] == 'host_task_limit' for other in state['pod_crashes']) >= 3:
                            state['crash_action'] = dict(uid=guard['pod_uid'], cause='host_task_limit',
                                                         asked='operator', at=crash['at'])
                        break
            guard['terminated'] = True
            state.setdefault('terminated_pods', []).append(guard['pod_uid'])
            state['termination_unconfirmed'] = False
            self._write_space_state_by_name(name, state)
        if not current_fetched:
            current = self._get('pod', name)
        if expected_uid and current and current.get('metadata', {}).get('uid') != expected_uid:
            return
        if current and (not guard or current.get('metadata', {}).get('uid') != guard['pod_uid']):
            # The Pod object itself proves an eviction before any container ran.
            if not self.before_admission(current.get('status', {}), allow_evicted=True):
                raise ExecutionPodError('termination_unconfirmed', 'No node guard binding exists for the running Pod')
        if state.get('termination_unconfirmed') and not guard and not current:
            raise ExecutionPodError('termination_unconfirmed', 'The previous Pod termination cannot be proven')

    def _clear_space_unconfirmed(self, scratch_space_id):
        with self.lock:
            state = self._read_space_state(scratch_space_id)
            if state is not None:
                state['termination_unconfirmed'] = False
                state.pop('stop_requested_at', None)
                self._write_space_state(scratch_space_id, state)

    def _require_space_termination_confirmed(self, scratch_space_id):
        state = self._read_space_state(scratch_space_id)
        if state is not None:
            if state.get('purging'):
                raise ExecutionPodError('purge_in_progress', 'Scratch Space purge is in progress')
            if state.get('termination_unconfirmed'):
                raise ExecutionPodError('termination_unconfirmed', 'A previous Pod termination has not been confirmed')

    def _mark_space_unconfirmed(self, scratch_space_id):
        with self.lock:
            state = self._read_space_state(scratch_space_id) or self._new_space_state(scratch_space_id)
            state['termination_unconfirmed'] = True
            self._write_space_state(scratch_space_id, state)

    def delete(self, scratch_space_id, *, defer_storage=False):
        from concurrent.futures import wait
        from control import scratch_resource_name
        name = scratch_resource_name(scratch_space_id)
        with self._space_lock(scratch_space_id):
            claim = self._get('pvc', self.config.get('claim_name', name))
            if claim and claim.get('spec', {}).get('volumeName'):
                self._volume_for_purge(claim)
            journal_paths = self._space_journal_paths(scratch_space_id)
            with self.lock:
                state = self._read_space_state_by_name(name) or self._new_space_state(scratch_space_id)
                state['purging'] = True
                self._write_space_state_by_name(name, state)
                operations = [self.futures[path.stem] for path in journal_paths if path.stem in self.futures]
            self._stop(scratch_space_id, reason='space_purged')
        if operations:
            _, pending = wait(operations, timeout=30)
            if pending:
                raise ExecutionPodError('purge_unconfirmed', 'Command workers have not finished')
        with self._space_lock(scratch_space_id):
            result = self._delete(scratch_space_id, defer_storage=defer_storage)
            self._purge_local_state(scratch_space_id)
            return result

    def _purge_local_state(self, scratch_space_id):
        from control import save
        journal_paths = self._space_journal_paths(scratch_space_id)
        session_paths = self._space_journal_paths(scratch_space_id, sessions=True)
        import json
        for path in journal_paths + session_paths:
            if path in journal_paths and path.exists():
                record = json.loads(path.read_bytes())
                if record.get('background'):
                    receipt = {key: record[key] for key in (
                        'operation_id', 'scratch_space_id', 'run_id', 'background', 'kind', 'status',
                        'outcome', 'exit_code', 'stop_reason', 'terminal_at', 'accepted_at',
                        'pod_stop_confirmed', 'run_stop_confirmed',
                    ) if key in record}
                    save(path, receipt)
                    self.journal_metadata[path.name] = self._prune_metadata(receipt)
                    continue
            path.unlink(missing_ok=True)
        with self.lock:
            names = self.journal_index.get(scratch_space_id, set())
            for path in journal_paths:
                if not path.exists():
                    names.discard(path.name)
                    self.journal_metadata.pop(path.name, None)
            self.session_index.pop(scratch_space_id, None)
            self._delete_space_state(scratch_space_id)
            self.foreground_jobs.pop(scratch_space_id, None)
            self.viewers.pop(scratch_space_id, None)

    def _delete(self, scratch_space_id, *, defer_storage=False):
        import time
        from control import scratch_resource_name
        name = scratch_resource_name(scratch_space_id)
        state = self._read_space_state_by_name(name) or {}
        claim_name = self.config.get('claim_name', name)
        claim = self._get('pvc', claim_name)
        volume = self._volume_for_purge(claim) if claim and claim.get('spec', {}).get('volumeName') else None
        if volume:
            self._record_volume(scratch_space_id, volume)
        elif state.get('volume'):
            volume = state['volume']
            current = self._get('pv', volume['name'])
            if claim and current:
                raise ExecutionPodError('purge_unconfirmed', 'Claim lost its recorded volume binding')
        self._terminate_recorded_pod(scratch_space_id)
        self.backend.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true'])
        self._clear_space_unconfirmed(scratch_space_id)
        # Task Layer cleanup holds the Space lock that other Pods need to
        # renew their leases. Recheck on the next pass while a reader holds
        # the claim or the provisioner is still deleting its volume.
        wait = '--wait=false' if defer_storage else '--wait=true'
        self.backend.kube(['delete', 'pvc', claim_name, '--ignore-not-found', wait])
        if defer_storage and self._get('pvc', claim_name):
            raise ExecutionPodError('purge_unconfirmed', 'Task Layer claim deletion is pending')
        if volume:
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                current = self._get('pv', volume['name'])
                if not current or current.get('metadata', {}).get('uid') != volume['uid']:
                    self._mark_purged(scratch_space_id)
                    return {'deleted': True}
                if defer_storage:
                    break
                time.sleep(.5)
            raise ExecutionPodError('purge_unconfirmed', 'Persistent volume deletion was not confirmed')
        if state.get('guard') and not state.get('purged'):
            raise ExecutionPodError('purge_unconfirmed', 'Persistent volume identity is unavailable')
        self._mark_purged(scratch_space_id)
        return {'deleted': True}

    def _volume_for_purge(self, claim):
        volume_name = claim['spec']['volumeName']
        volume = self._get('pv', volume_name)
        if not volume:
            raise ExecutionPodError('purge_unconfirmed', 'Bound persistent volume is unavailable')
        metadata, spec = volume.get('metadata', {}), volume.get('spec', {})
        if spec.get('claimRef', {}).get('uid') != claim.get('metadata', {}).get('uid'):
            raise ExecutionPodError('purge_unconfirmed', 'Persistent volume claim identity does not match')
        if spec.get('persistentVolumeReclaimPolicy') != 'Delete':
            raise ExecutionPodError('purge_unsupported', 'Persistent volume reclaim policy must be Delete')
        finalizers = set(metadata.get('finalizers', []))
        if not finalizers.intersection({'external-provisioner.volume.kubernetes.io/finalizer',
                                        'kubernetes.io/pv-controller'}):
            raise ExecutionPodError('purge_unsupported', 'Persistent volume deletion finalizer is unavailable')
        if not metadata.get('uid'):
            raise ExecutionPodError('purge_unconfirmed', 'Persistent volume UID is unavailable')
        if isinstance(getattr(self.backend, 'binding', None), dict):
            from layer_checkpoint import verify_claim
            verify_claim(self, claim, pv=volume)
        return {'name': volume_name, 'uid': metadata['uid']}

    def _record_volume(self, scratch_space_id, volume):
        from control import scratch_resource_name
        with self.lock:
            state = self._read_space_state(scratch_space_id)
            if state is None:
                if not self._in_memory_spaces:
                    raise FileNotFoundError(self._space_state_path(scratch_resource_name(scratch_space_id)))
                state = self._new_space_state(scratch_space_id)
            previous = state.get('volume')
            if previous and previous != volume:
                raise ExecutionPodError('purge_unconfirmed', 'Scratch Space persistent volume identity changed')
            state.update(volume=volume, purged=False)
            self._write_space_state(scratch_space_id, state)

    def _mark_purged(self, scratch_space_id):
        with self.lock:
            state = self._read_space_state(scratch_space_id)
            if state is not None:
                for key in ('last_good_image', 'image_fallback', 'crash_action', 'system_reset_uid', 'startup_problem', 'pod_crashes', 'oom_capacity'):
                    state.pop(key, None)
                state.update(purged=True, volume=None)
                self._write_space_state(scratch_space_id, state)

    def recover_commands(self):
        """Restore watches without replaying commands or blocking startup on Kubernetes."""
        import json
        for state in self._iter_space_states(log_errors=True):
            try:
                if not state.get('purged'):
                    self.touch_space(state['scratch_space_id'])
                    self.helper_checks.add(state['scratch_space_id'])
            except Exception as error:
                log.warning('Execution Pod Space recovery failed: ' + str(error))
        directory = self.backend.root / 'execution-v2'
        if not directory.exists():
            return
        for path in directory.glob('*.json'):
            try:
                record = json.loads(path.read_bytes())
                operation = record['operation_id']
                if record['status'] == 'queued':
                    self._update_command(operation, status='cancelled', outcome='not_started')
                elif (record.get('background') and record.get('kind') != 'python_session'
                      and background_end_pending(record) and record['status'] in ('running', 'interrupted')):
                    # A timed Background command has a journaled key and still needs its deadline backstop.
                    # Other Docker Background keys are in memory only.
                    if record.get('docker_enabled') and not record.get('time_limited'):
                        self._update_command(operation, status='interrupted', outcome='unknown')
                        continue
                    self._watch_background(record, claim=record.get('kind') != 'left')
                elif record['status'] == 'running':
                    if record.get('docker_enabled') and not record.get('result_proof_key'):
                        self._update_command(operation, status='interrupted', outcome='unknown')
                        continue
                    scratch_id, run_id = record['scratch_space_id'], record['run_id']
                    foreground = not record.get('background')
                    with self.lock:
                        if scratch_id not in self.queues:
                            self.queues[scratch_id] = CommandQueue(record.get('command_slots', 8))
                        queue = self.queues[scratch_id]
                        if foreground:
                            self.foreground_jobs[scratch_id] = self.foreground_jobs.get(scratch_id, 0) + 1
                        try:
                            if record.get('kind') == 'python_session':
                                future = queue.submit_session(operation, self._resume_command)
                            else:
                                future = queue.submit(run_id, operation, self._resume_command)
                        except Exception:
                            if foreground:
                                self.foreground_jobs[scratch_id] -= 1
                            raise
                        self.futures[operation] = future
                        future.add_done_callback(lambda done, op=operation: self._cancelled_command(op, done))
            except Exception as error:
                log.warning('Execution Pod command recovery failed: ' + str(error))

    def _command_path(self, operation_id):
        import uuid
        base = operation_id[:-5] if isinstance(operation_id, str) and operation_id.endswith('.left') else operation_id
        if not isinstance(base, str) or str(uuid.UUID(base)) != base:
            raise ValueError('canonical operation UUID required')
        directory = self.backend.root / 'execution-v2'
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        return directory / (operation_id + '.json')

    def _read_command(self, operation_id):
        import json
        try:
            return json.loads(self._command_path(operation_id).read_bytes())
        except FileNotFoundError:
            raise ExecutionPodError('command_not_found', 'Command does not exist') from None

    def _update_command(self, operation_id, *, allow_late=False, **fields):
        import time
        from control import save
        self._ensure_journal_index()
        with self.lock:
            record = self._read_command(operation_id)
            if allow_late and (record.get('status') != 'interrupted' or record.get('pod_stop_confirmed')):
                return record
            terminal = ('completed', 'timed_out', 'stopped', 'cancelled', 'failed', 'interrupted')
            if (record.get('status') in terminal and fields.get('status') != record.get('status')
                    and not (allow_late and record.get('status') == 'interrupted')):
                return record
            if allow_late:
                record.pop('error_code', None)
                record.pop('message', None)
            if fields.get('status') in terminal:
                fields.setdefault('terminal_at', record.get('terminal_at', time.time())
                                  if fields['status'] == record.get('status') else time.time())
            record.update(fields)
            if record['status'] != 'running':
                self.saved_previews.pop(operation_id, None)
            path = self._command_path(operation_id)
            save(path, record)
            self.journal_metadata[path.name] = self._prune_metadata(record)
            return record

    def command_result(self, operation_id, *, retry_stop=True, observe_late=True):
        import base64
        import json
        import time
        record = self._read_command(operation_id)
        if (observe_late and record.get('status') == 'running' and record.get('kind') == 'shell'
                and not record.get('docker_enabled') and not record.get('background')):
            self._refresh_saved_preview(record)
        if (observe_late and record.get('status') == 'interrupted' and background_end_pending(record)
                and (record.get('time_limited') or time.time() - record.get('terminal_at', 0) < LATE_RESULT_SECONDS)):
            try:
                pod = self._get('pod', record['pod'])
                uid = (pod or {}).get('metadata', {}).get('uid')
                if uid and uid != record['pod_uid']:
                    self._update_command(operation_id, status='interrupted', stop_reason='pod_lost',
                                         pod_stop_confirmed=True, stop_pending=False, terminal_at=time.time())
                if uid and uid == record['pod_uid']:
                    adopted = False
                    if (not record.get('docker_enabled') or record.get('time_limited')
                            or record.get('result_proof_key')):
                        observed = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                                     helper_command('result', operation_id), check=False, timeout=5)
                        if observed.returncode == 0:
                            outcome = json.loads(observed.stdout)
                            if (outcome.get('operation_id') == operation_id and outcome.get('run_id') == record['run_id']
                                    and outcome.get('status') in ('completed', 'timed_out', 'stopped')
                                    and self._background_proof_valid(record, outcome)
                                    and (not record.get('result_proof_key') or verify_adopted_result(
                                        outcome, record['result_proof_key'].encode('ascii')))):
                                self._finish_command(record, outcome, allow_late=True)
                                adopted = True
                    if not adopted and retry_stop and record.get('stop_pending') and not record.get('time_limited'):
                        self._stop_untracked_command(record)
            except Exception:
                pass
        if retry_stop and record.get('status') == 'failed' and record.get('stop_pending'):
            self._stop_untracked_command(record)
        with self.lock:
            record = self._read_command(operation_id)
            result = {key: record[key] for key in ('operation_id', 'scratch_space_id', 'run_id',
                      'status', 'background', 'pod_uid', 'outcome', 'exit_code', 'stdout', 'stderr', 'truncated',
                      'accepted_at', 'running_at', 'terminal_at',
                      'error_code', 'message', 'session_replaced', 'output_fetched_at', 'left_running', 'stop_reason', 'output_tail',
                      'stop_pending') if key in record}
            if record.get('time_limited') and record['status'] == 'interrupted' and background_end_pending(record):
                result['status'] = 'running'
            if record.get('kind') == 'python_cell' and 'session_operation_id' in record:
                result['session_id'] = record['session_operation_id']
            if record['status'] == 'running' and operation_id in self.live_output:
                result.update(self.live_output[operation_id])
            if record['status'] == 'running' and operation_id in self.saved_previews:
                result.update(self.saved_previews[operation_id].get('published', {}))
            if record.get('kind') == 'python_cell' and record['status'] == 'completed' and record.get('exit_code') == 0:
                try:
                    result['python_result'] = json.loads(base64.b64decode(record['stdout'], validate=True))
                except (ValueError, KeyError):
                    result['python_result'] = {'status': 'failed', 'code': 'python_result_invalid',
                                               'message': 'Python result was unavailable or truncated'}
            return result

    def refuse_command(self, operation_id, scratch_space_id, run_id):
        import time
        from control import save, scratch_resource_name
        scratch_resource_name(scratch_space_id)
        if not isinstance(run_id, str) or not run_id or len(run_id) > 256 or '\x00' in run_id:
            raise ValueError('invalid run_id')
        if not isinstance(operation_id, str) or operation_id.endswith('.left'):
            raise ValueError('canonical operation UUID required')
        path = self._command_path(operation_id)
        with self._space_lock(scratch_space_id):
            self.prune_space(scratch_space_id)
            with self.lock:
                if path.exists():
                    prior = self._read_command(operation_id)
                    if prior.get('status') == 'refused':
                        if prior.get('scratch_space_id') != scratch_space_id or prior.get('run_id') != run_id:
                            raise ExecutionPodError('command_conflict', 'Operation ID belongs to another Run')
                        return {'refused': True}
                    return {'refused': False, 'status': prior['status']}
                record = {'operation_id': operation_id, 'scratch_space_id': scratch_space_id,
                          'run_id': run_id, 'status': 'refused', 'terminal_at': time.time()}
                save(path, record)
                self.journal_index.setdefault(scratch_space_id, set()).add(path.name)
                self.journal_metadata[path.name] = self._prune_metadata(record)
                if self._read_space_state(scratch_space_id) is None:
                    self.touch_space(scratch_space_id)
                return {'refused': True}

    def submit_command(self, request, *, kind='shell', session_operation_id=None, client_digest=None, session_replaced=False,
                       client_fields=None):
        with self._space_lock(request['scratch_space_id']):
            result, launch = self._submit_command(request, kind=kind, session_operation_id=session_operation_id,
                                                  client_digest=client_digest, session_replaced=session_replaced,
                                                  client_fields=client_fields)
        return self._start_background(result) if launch else result

    def _check_command_room(self, scratch_id, pod, foreground):
        """The caller holds this allocation's lifecycle lock only until submit returns."""
        import json
        import time
        metadata = pod['metadata']
        uid = metadata['uid']
        annotations = metadata['annotations']
        cached = self.room_samples.get(scratch_id)
        if cached and cached[0] == uid and time.monotonic() < cached[1]:
            sample = cached[2]
        else:
            try:
                response = self.backend.kube(['exec', metadata['name'], '-c', 'execution', '--'] +
                                             helper_command('room', uid), timeout=5)
                sample = json.loads(response.stdout)
                if (sample['pod_uid'] != uid or
                        any(type(sample.get(k)) is not int for k in ('memory_bytes', 'memory_limit', 'threads', 'process_limit')) or
                        min(sample['memory_limit'], sample['process_limit']) <= 0 or
                        min(sample['memory_bytes'], sample['threads']) < 0):
                    raise ValueError('invalid room sample')
            except (OSError, RuntimeError, ValueError, TypeError, KeyError, TimeoutExpired) as error:
                raise ExecutionPodError('admission_unverified', 'Waiting for a current Execution Pod usage sample') from error
            with self.lock:
                self.room_samples[scratch_id] = uid, time.monotonic() + 1, sample
        limit = int(annotations['aidash.run/command-slots'])
        if 'aidash.run/oom-at' in annotations:
            recovered = int(max(0, time.time() - float(annotations['aidash.run/oom-at'])) // 300)
            limit = min(limit, int(annotations['aidash.run/oom-slots']) + recovered)
        running = self.foreground_jobs.get(scratch_id, 0)
        memory = 100 * sample['memory_bytes'] // sample['memory_limit']
        threads = 100 * sample['threads'] // sample['process_limit']
        if (foreground and running >= limit) or memory >= 80 or threads >= 80:
            message = (f'Scratch Space busy: {running}/{limit} commands, memory {memory}%, '
                       f"threads {sample['threads']}/{sample['process_limit']}")
            background = self._running_background_command(scratch_id)
            if background:
                message += f', running background command {background}'
            raise ExecutionPodError('queue_full', message)

    def _running_background_command(self, scratch_id):
        """A short name for one running background command of this allocation, or None."""
        import json
        for path in self._space_journal_paths(scratch_id):
            try:
                record = json.loads(path.read_bytes())
            except (OSError, ValueError):
                continue
            if (record.get('background') and record.get('status') == 'running'
                    and record.get('kind') != 'python_session' and isinstance(record.get('code'), str)):
                command = ' '.join(record['code'].split())
                return command if len(command) <= 60 else command[:57] + '...'
        return None

    def _submit_command(self, request, *, kind='shell', session_operation_id=None, client_digest=None, session_replaced=False,
                        client_fields=None):
        import json
        import secrets
        import shutil
        import time
        from control import save, scratch_resource_name

        operation_id = request['operation_id']
        if not isinstance(operation_id, str) or operation_id.endswith('.left'):
            raise ValueError('canonical operation UUID required')
        path = self._command_path(operation_id)
        scratch_id, run_id, code = request['scratch_space_id'], request['run_id'], request['code']
        if path.exists():
            self.prune_space(scratch_id)
        with self.lock:
            if path.exists() and self._read_command(operation_id).get('status') == 'refused':
                raise ExecutionPodError('command_refused', 'Command operation was refused')
        if not self.admitted:
            raise ExecutionPodError('admission_unverified', 'Execution Pod admission has not been verified')
        name = scratch_resource_name(scratch_id)
        if not isinstance(run_id, str) or not run_id or len(run_id) > 256 or '\x00' in run_id:
            raise ValueError('run_id must be a nonempty string without NUL')
        if kind in RUN_SESSION_KINDS:
            self._check_sessions_open(scratch_id, run_id)
        env = request.get('env', {})
        if not isinstance(env, dict) or any(not isinstance(k, str) or not isinstance(v, str) or '\x00' in k or '\x00' in v for k, v in env.items()):
            raise ValueError('environment must contain strings without NUL')
        if env:
            raise ValueError('custom environment is not supported')
        code_limit = 131072 if kind == 'python_cell' else 65536
        if not isinstance(code, str) or '\x00' in code or len(code.encode('utf-8')) > code_limit:
            raise ValueError('command exceeds the code limit')
        cwd = request.get('cwd', '.')
        validate_cwd(cwd)
        background = request.get('background', False)
        if type(background) is not bool:
            raise ValueError('background must be a boolean')
        seconds = execution_timeout(request)
        time_limited = background and kind == 'shell'
        notify_on_exit = request.get('notify_on_exit', False)
        if type(notify_on_exit) is not bool or (notify_on_exit and not time_limited):
            raise ValueError('notify_on_exit requires a time-limited Background process')
        credential = request.get('proxy_credential')
        proxy = None
        if credential is not None:
            endpoint = tenant_proxy_endpoint(self.config, credential)
            if not endpoint:
                raise ValueError('proxy endpoint is unavailable')
            proxy = pod_proxy_url(endpoint, credential)
        digest = request_identity(request)
        with self.lock:
            self._require_space_termination_confirmed(scratch_id)
            if path.exists():
                prior = self._read_command(operation_id)
                if prior.get('status') == 'refused':
                    raise ExecutionPodError('command_refused', 'Command operation was refused')
                if prior.get('request_digest') != digest:
                    log_command_conflict(operation_id, 'submit', prior.get('request_fields'), request)
                    raise ExecutionPodError('command_conflict', 'Operation ID was already used for another command')
                return self.command_result(operation_id, observe_late=False), False
        self._check_run_open(scratch_id, run_id, kind)
        self.prune_space(scratch_id)
        disk = shutil.disk_usage(path.parent)
        floor = runner_min_free_bytes()
        if disk.free < floor:
            raise ExecutionPodError('runner_disk_full',
                                    f'Runner state volume has {gibibytes(disk.free)} free '
                                    f'(needs at least {gibibytes(floor)})')
        pod = self._get('pod', name)
        if self._pod_update_due(scratch_id, pod, time.time()):
            self.helper_checks.add(scratch_id)
            raise ExecutionPodError('pod_updating', 'Execution Pod is updating; retry shortly')
        protocol = self._verify_helper(pod) if pod else HELPER_PROTOCOL
        if (pod and pod.get('status', {}).get('phase') == 'Running'
                and pod.get('metadata', {}).get('annotations', {}).get('aidash.run/command-admission') == '1'
                and pod['metadata'].get('uid') == self._admitted_uid_for(scratch_id, pod)):
            self._check_command_room(scratch_id, pod, not background)
        with self.lock:
            # Different Spaces use different lifecycle locks, so another Space
            # may have claimed this operation while the Pod lookup was running.
            if path.exists():
                prior = self._read_command(operation_id)
                if prior.get('status') == 'refused':
                    raise ExecutionPodError('command_refused', 'Command operation was refused')
                if prior.get('request_digest') != digest:
                    log_command_conflict(operation_id, 'submit_recheck', prior.get('request_fields'), request)
                    raise ExecutionPodError('command_conflict', 'Operation ID was already used for another command')
                return self.command_result(operation_id, observe_late=False), False
            if not pod or pod.get('status', {}).get('phase') != 'Running':
                raise ExecutionPodError('pod_unavailable', 'Execution Pod is not running')
            uid = pod.get('metadata', {}).get('uid')
            if not isinstance(uid, str) or not uid:
                raise ExecutionPodError('pod_unavailable', 'Execution Pod UID is unavailable')
            if self._admitted_uid_for(scratch_id, pod) != uid:
                raise ExecutionPodError('admission_unverified', 'Execution Pod has not passed admission')
            containers = pod.get('spec', {}).get('containers', [])
            execution = next((item for item in containers if item.get('name') == 'execution'), None)
            if execution is None:
                raise ExecutionPodError('pod_unavailable', 'Execution Pod container is unavailable')
            caps = set(execution.get('securityContext', {}).get('capabilities', {}).get('add', []))
            if ('NET_ADMIN' in caps) != ('NET_RAW' in caps):
                raise ExecutionPodError('admission_unverified', 'Execution Pod capability configuration is invalid')
            docker = 'NET_ADMIN' in caps
            record = {'operation_id': operation_id, 'scratch_space_id': scratch_id, 'run_id': run_id,
                      'code': code, 'cwd': cwd, 'timeout_seconds': seconds, 'background': background,
                      'pod': name, 'pod_uid': uid, 'docker_enabled': docker, 'status': 'queued',
                      'request_digest': digest, 'accepted_at': time.time(), 'kind': kind,
                      'time_limited': time_limited, 'notify_on_exit': notify_on_exit, 'persistent_stop': True,
                      'helper_protocol': protocol}
            record['command_slots'] = int(pod.get('metadata', {}).get('annotations', {}).get('aidash.run/command-slots', '8'))
            if kind == 'mcp_session':
                # The admitted Pod can still have a different limit from the current Runner config.
                legacy = next((item.get('value') for item in execution.get('env', [])
                               if item.get('name') == 'AIDASH_PROCESS_LIMIT'), None)
                if isinstance(legacy, str) and legacy.isascii() and legacy.isdecimal():
                    record['process_limit'] = int(legacy)
                elif self._in_memory_spaces:
                    space = self._read_space_state_by_name(name) or {}
                    guard = space.get('guard') or {}
                    if guard.get('pod_uid') == uid and guard.get('host_evidence') is not None:
                        record['process_limit'] = verified_guest_limit(guard.get('host_evidence'))
                    else:
                        annotated = (pod.get('metadata', {}).get('annotations') or {}).get('aidash.run/process-limit')
                        if isinstance(annotated, str) and annotated.isascii() and annotated.isdecimal():
                            record['process_limit'] = int(annotated)
                else:
                    space_path = self.backend.root / 'execution-v2-spaces' / (name + '.json')
                    space = json.loads(space_path.read_bytes())
                    guard = space.get('guard') or {}
                    if guard.get('pod_uid') == uid:
                        record['process_limit'] = verified_guest_limit(guard.get('host_evidence'))
            detached = background and kind != 'python_session'
            if detached:
                record.update(status='running', running_at=time.time())
                if time_limited or (kind == 'mcp_session' and not docker):
                    record['result_proof_key'] = secrets.token_hex(32)
            record['proxy_credential_given'] = credential is not None
            if session_replaced:
                record['session_replaced'] = True
            if session_operation_id:
                record['session_operation_id'] = session_operation_id
            if client_digest:
                record['client_digest'] = client_digest
            if client_fields:
                record['client_fields'] = client_fields
            record['request_fields'] = request_fields(request)
            save(path, record)
            if proxy is not None:
                self.process_proxies[operation_id] = proxy
            self.journal_index.setdefault(scratch_id, set()).add(path.name)
            self.journal_metadata[path.name] = self._prune_metadata(record)
            self.touch_space(scratch_id)
            if detached:
                return record, True
            if not background:
                self.foreground_jobs[scratch_id] = self.foreground_jobs.get(scratch_id, 0) + 1
            if scratch_id not in self.queues:
                self.queues[scratch_id] = CommandQueue(record.get('command_slots', 8))
            queue = self.queues[scratch_id]
            try:
                if kind == 'python_session':
                    future = queue.submit_session(operation_id, self._execute_command)
                else:
                    future = queue.submit(run_id, operation_id, self._execute_command)
            except Exception:
                self.process_proxies.pop(operation_id, None)
                if not background:
                    self.foreground_jobs[scratch_id] -= 1
                self._update_command(operation_id, status='cancelled', outcome='not_started',
                                     error_code='runner_unavailable', message='Runner could not start the command thread')
                raise
            self.futures[operation_id] = future
            future.add_done_callback(lambda done: self._cancelled_command(operation_id, done))
            return self.command_result(operation_id, observe_late=False), False

    def _cancelled_command(self, operation_id, future):
        with self.lock:
            try:
                if future.cancelled():
                    self.process_proxies.pop(operation_id, None)
                    self._update_command(operation_id, status='cancelled', outcome='not_started')
                record = self._read_command(operation_id)
            except ExecutionPodError as error:
                if error.code != 'command_not_found':
                    raise
                self.futures.pop(operation_id, None)
                return
            if not record['background']:
                scratch_id = record['scratch_space_id']
                self.foreground_jobs[scratch_id] = max(0, self.foreground_jobs.get(scratch_id, 0) - 1)
                self.touch_space(scratch_id)
            self.futures.pop(operation_id, None)

    @staticmethod
    def _check_background_start(result):
        if result and result.get('error_code') in ('pod_process_limit', 'watcher_start_failed'):
            raise ExecutionPodError(result['error_code'], result['message'])

    def _start_background(self, record):
        import json
        import secrets
        import time

        start_by = time.monotonic() + BACKGROUND_START_SECONDS
        operation = record['operation_id']
        with self.lock:
            proxy = self.process_proxies.pop(operation, None)
            latest = self._read_command(operation)
            if latest['status'] != 'running':
                return self.command_result(operation, observe_late=False)
            key = record.get('result_proof_key')
            if not key and record['docker_enabled']:
                key = secrets.token_hex(32)
                self.left_result_keys[operation] = key.encode('ascii')
        deadline = str(record['timeout_seconds']) if record['time_limited'] else 'background'
        mode = 'docker' if record['docker_enabled'] else 'normal'
        limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
        args = helper_command('supervise', mode, 'background', operation, record['run_id'], record['cwd'],
                              deadline, record['pod_uid'], record['code'], str(limit))
        lines = []
        if key:
            args.append('proof-stdin')
            lines.append(key)
        if proxy:
            args.append('proxy-stdin')
            lines.append(proxy)
        data = ''.join(line + '\n' for line in lines).encode() or None
        argv = ['exec'] + (['-i'] if data else []) + [record['pod'], '-c', 'execution', '--'] + args
        started = False
        try:
            arguments, bundle = self._prepare_exec(argv)
            response = self.backend.kube(arguments, data=(bundle + (data or b'')) if bundle else data,
                                         timeout=BACKGROUND_START_SECONDS)
            receipt = json.loads(response.stdout)
            limit = receipt.get('process_limit')
            if receipt.get('error_code') == 'pod_process_limit' and type(limit) is int and limit > 0:
                with self.lock:
                    self.left_result_keys.pop(operation, None)
                self._update_command(operation, status='failed', outcome='not_started',
                                     error_code='pod_process_limit', message=_pod_process_limit_message(limit))
                return self.command_result(operation, observe_late=False)
            started = receipt.get('started') is True
        except Exception as error:
            self._log_background(f'start receipt unavailable for {operation}', error)
        # A lost receipt may leave a supervisor running. Claim only if no supervisor
        # acquired the operation yet, fencing delayed requests without replaying them.
        self._watch_background(record, claim=not started,
                               cleanup_timeout=min(BACKGROUND_POLL_SECONDS, start_by - time.monotonic()))
        return self.command_result(operation, observe_late=False, retry_stop=False)

    @staticmethod
    def _log_background(message, error):
        # Exception strings from exec may include command arguments or user output.
        log.warning(f'Execution Pod Background {message}: {type(error).__name__}')

    def _watch_background(self, record, *, claim=False, cleanup_timeout=BACKGROUND_POLL_SECONDS):
        pod = (record['pod'], record['pod_uid'])
        operation = record['operation_id']
        limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
        state = {'claim': claim, 'output': BoundedOutput(limit), 'offsets': {'stdout': 0, 'stderr': 0},
                 'missing_since': None, 'output_retry_at': None}
        with self.lock:
            active = self.background_watches.get(pod)
            if active is not None:
                active.setdefault(operation, state)
                return
            active = self.background_watches[pod] = {operation: state}
            try:
                Thread(target=self._watch_pod, args=(pod, active),
                       name='execution-background-' + record['pod'], daemon=True).start()
                return
            except Exception as error:
                del self.background_watches[pod]
                self._log_background(f'watcher start failed for {operation}', error)
        failed = self._update_command(operation, status='failed', outcome='unknown', stop_pending=True,
                                      error_code='watcher_start_failed',
                                      message='Runner could not start the Execution Pod Background watcher')
        if failed['status'] == 'failed' and cleanup_timeout > 0:
            try:
                self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                  helper_command('stop', operation, record['pod_uid']), timeout=cleanup_timeout)
                self._update_command(operation, status='failed', stop_pending=False)
            except Exception as error:
                self._log_background(f'cleanup failed for {operation}', error)
        with self.lock:
            self.left_result_keys.pop(operation, None)

    def _watch_pod(self, pod, active):
        import time
        failures = 0
        try:
            while True:
                next_poll = time.monotonic() + BACKGROUND_POLL_SECONDS
                with self.lock:
                    snapshot = tuple(active.items())
                records = {}
                retired = []
                for operation, state in snapshot:
                    try:
                        record = self._read_command(operation)
                        if (record['status'] == 'running' or state.get('collecting_exit_output')
                                or (record.get('time_limited') and background_end_pending(record))):
                            records[operation] = (record, state)
                        else:
                            retired.append(operation)
                    except ExecutionPodError as error:
                        if error.code == 'command_not_found':
                            retired.append(operation)
                        else:
                            self._log_background(f'journal read failed for {operation}', error)
                    except Exception as error:
                        self._log_background(f'journal read failed for {operation}', error)
                with self.lock:
                    for operation in retired:
                        del active[operation]
                        self.left_result_keys.pop(operation, None)
                        self.live_output.pop(operation, None)
                    if not active:
                        del self.background_watches[pod]
                        return
                    # Rotate output priority so every process advances when the
                    # batch output budget runs out before the end of the list.
                    first = next(iter(active))
                    active[first] = active.pop(first)
                if records:
                    try:
                        healthy = self._poll_background(pod, records, fallback=failures >= BACKGROUND_POLL_FAILURES)
                        failures = 0 if healthy else failures + 1
                    except Exception as error:
                        failures += 1
                        self._log_background(f'poll failed for Pod {pod[0]}', error)
                    for record, state in records.values():
                        if state.get('terminal_seen'):
                            continue
                        try:
                            self._background_backstop(record)
                        except Exception as error:
                            self._log_background(f'deadline stop failed for {record["operation_id"]}', error)
                time.sleep(max(0, next_poll - time.monotonic()))
        finally:
            with self.lock:
                if self.background_watches.get(pod) is active:
                    del self.background_watches[pod]

    def _poll_background(self, pod, records, *, fallback=False):
        import json
        from sandbox_v2 import BACKGROUND_POLL_BYTES

        name, uid = pod
        current = self._get('pod', name)
        if (not current or current.get('metadata', {}).get('uid') != uid
                or current.get('status', {}).get('phase') in ('Failed', 'Succeeded')):
            # Match the drain path: absence alone is not proof of termination.
            proof = {'stop_reason': 'pod_lost', 'pod_stop_confirmed': True, 'stop_pending': False} if current else {}
            for operation, (record, state) in records.items():
                state['collecting_exit_output'] = False
                if proof or record['status'] != 'interrupted':
                    self._update_command(operation, status='interrupted', outcome='unknown', **proof,
                                         **dict(state['output'].public(), truncated=True))
            return True

        def probe(batch, budget):
            request = {operation: {'offsets': state['offsets'], 'claim': state['claim']}
                       for operation, (_, state) in batch.items()}
            response = self.backend.kube(['exec', '-i', name, '-c', 'execution', '--'] +
                                         helper_command('results', uid, str(budget)),
                                         data=json.dumps(request).encode(), timeout=BACKGROUND_POLL_SECONDS)
            observations = json.loads(response.stdout)
            if not isinstance(observations, dict) or set(observations) != set(batch):
                raise ValueError('invalid Background poll response')
            healthy = True
            for operation, (record, state) in batch.items():
                try:
                    observed = observations[operation]
                    if 'error' in observed:
                        raise ValueError('Background helper could not read operation')
                    budget -= self._observe_background(record, state, observed)
                except Exception as error:
                    self._log_background(f'observation failed for {operation}', error)
                    state['missing_since'] = None
                    healthy = False
                    # A malformed response may have already spent the poll's read budget.
                    budget = 0
            return healthy, budget

        if not fallback:
            return probe(records, BACKGROUND_POLL_BYTES)[0]
        healthy, budget = True, BACKGROUND_POLL_BYTES
        for operation, item in records.items():
            try:
                success, budget = probe({operation: item}, budget)
                healthy &= success
            except Exception as error:
                self._log_background(f'fallback probe failed for {operation}', error)
                budget = 0
                healthy = False
        return healthy

    def _observe_background(self, record, state, observed):
        import base64
        import time

        operation = record['operation_id']
        if observed.get('claimed') is True:
            self._update_command(operation, allow_late=record['status'] == 'interrupted',
                                 status='cancelled', outcome='not_started', stop_pending=False)
            return 0
        state['claim'] = False
        outcome = observed.get('result')
        valid = (isinstance(outcome, dict) and outcome.get('operation_id') == operation
                 and outcome.get('run_id') == record['run_id']
                 and outcome.get('status') in ('completed', 'timed_out', 'stopped')
                 and self._background_proof_valid(record, outcome))
        if outcome is not None and not valid:
            self._log_background(f'result rejected for {operation}', ValueError())
        state['terminal_seen'] = valid
        self._refresh_background_start(record, observed)

        output, offsets = state['output'], state['offsets']
        incomplete = False
        read = 0
        for stream, offset in offsets.items():
            chunk = observed['output'].get(stream)
            if chunk is None:
                incomplete = True
                continue
            data = base64.b64decode(chunk['data'], validate=True)
            if chunk['next_offset'] != offset + len(data):
                raise ValueError('invalid Background output offset')
            offsets[stream] += len(data)
            read += len(data)
            output.add(stream, data)
            incomplete |= not chunk['eof']
        now = time.monotonic()
        if read or valid:
            preview = output.public()
            if valid and record.get('notify_on_exit') and isinstance(outcome.get('output_tail'), str):
                preview['output_tail'] = outcome['output_tail']
            with self.lock:
                self.live_output[operation] = dict(preview, output_fetched_at=time.time())
        if valid:
            if incomplete and not outcome.get('output_incomplete'):
                if read or state['output_retry_at'] is None:
                    state['output_retry_at'] = now + OUTPUT_RETRY_SECONDS
                if now < state['output_retry_at']:
                    if record.get('notify_on_exit') and not state.get('collecting_exit_output'):
                        # Publish the signed exit on this poll. Continue filling the
                        # journal's output in later polls under the same read budget.
                        self._finish_command(record, outcome, dict(preview, truncated=True),
                                             allow_late=record['status'] == 'interrupted')
                        state['collecting_exit_output'] = True
                    return read
            preview['truncated'] |= incomplete or bool(outcome.get('output_truncated') or outcome.get('output_incomplete'))
            if state.get('collecting_exit_output'):
                preview.pop('output_tail', None)
                self._update_command(operation, status=record['status'], **preview)
                state['collecting_exit_output'] = False
            else:
                self._finish_command(record, outcome, dict(preview, output_incomplete=incomplete),
                                     allow_late=record['status'] == 'interrupted')
        elif state.get('collecting_exit_output'):
            if now >= state['output_retry_at']:
                state['collecting_exit_output'] = False
        elif observed['running']:
            state['missing_since'] = None
        elif state['missing_since'] is None:
            state['missing_since'] = now
        elif now - state['missing_since'] >= 30 and record['status'] == 'running':
            self._update_command(operation, status='interrupted', outcome='unknown', stop_pending=True,
                                 **self._partial_output(record))
            if not record.get('time_limited'):
                self._stop_untracked_command(record)
        return read

    def _background_backstop(self, record):
        import time
        if not record.get('time_limited'):
            return
        operation = record['operation_id']
        latest = self._read_command(operation)
        end = background_deadline(latest)
        if not background_end_pending(latest) or time.time() < end + BACKGROUND_STOP_GRACE_SECONDS:
            return
        if not latest.get('requested_stop_reason'):
            self._update_command(operation, status=latest['status'], requested_stop_reason='deadline')
        # The helper verifies the Pod UID before signaling; keep retrying if an
        # exec loses its response or the supervisor has not published its marker.
        self.backend.kube(['exec', latest['pod'], '-c', 'execution', '--'] +
                          helper_command('stop', operation, latest['pod_uid']), timeout=BACKGROUND_POLL_SECONDS)

    def _await_normal_result(self, record, deadline, *, publish_saved=False, reconcile_until=None):
        import json
        import time
        name, operation_id = record['pod'], record['operation_id']
        missing_since = None
        unsigned_running = False
        preview_at = 0
        preview = None
        if publish_saved:
            limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
            preview = {'output': BoundedOutput(limit), 'offsets': {'stdout': 0, 'stderr': 0}}
        interval = 5 if publish_saved and record.get('background') else 2
        while True:
            if self._read_command(operation_id).get('status') == 'interrupted':
                return None
            try:
                if publish_saved and time.monotonic() >= preview_at:
                    preview_at = time.monotonic() + interval
                    try:
                        output = self._preview_saved_output(record, preview)
                        output['output_fetched_at'] = time.time()
                        with self.lock:
                            self.live_output[operation_id] = output
                    except Exception:
                        pass
                observed = self.backend.kube(['exec', name, '-c', 'execution', '--'] +
                                             helper_command('result', operation_id), check=False)
                if observed.returncode == 0:
                    outcome = json.loads(observed.stdout)
                    if not self._background_proof_valid(record, outcome):
                        raise ValueError('unverified command result')
                    if record.get('result_proof_key') and not verify_adopted_result(
                            outcome, record['result_proof_key'].encode('ascii')):
                        raise ValueError('invalid command result signature')
                    return outcome
                pod = self._get('pod', name)
                if not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']:
                    if publish_saved:
                        self._update_command(operation_id, status='interrupted', outcome='unknown',
                                             **({'stop_reason': 'pod_lost', 'pod_stop_confirmed': True} if pod else {}),
                                             **self._partial_output(record))
                    return None
                if pod.get('status', {}).get('phase') in ('Failed', 'Succeeded'):
                    return None
                running = self.backend.kube(['exec', name, '-c', 'execution', '--'] +
                                            helper_command('running', operation_id), check=False)
                state = json.loads(running.stdout) if running.returncode == 0 else {}
                if state.get('running') is True:
                    missing_since = None
                    marker = state.get('supervisor', {})
                    started = marker.get('running_at')
                    key = record.get('result_proof_key')
                    timeout = record.get('timeout_seconds')
                    if (deadline is not None and key and type(started) in (float, int)
                            and type(timeout) in (float, int)
                            and marker.get('operation_id') == operation_id and marker.get('pod_uid') == record['pod_uid']
                            and verify_adopted_result(marker, key.encode('ascii'))):
                        # START_LIMIT bounds the wait for the supervisor to start the
                        # command. Once it is running, only the command's own Time
                        # Limit plus the 60 s publication grace may end the wait.
                        deadline = time.monotonic() + started + timeout + 60 - time.time()
                    elif deadline is not None and not unsigned_running and type(timeout) in (float, int):
                        # The supervisor reports the command running but its signed
                        # marker is not available yet; do not call it lost at launch
                        # + START_LIMIT.
                        deadline = max(deadline, time.monotonic() + timeout + 60)
                        unsigned_running = True
                elif running.returncode == 0:
                    if missing_since is None:
                        missing_since = time.monotonic()
                    elif time.monotonic() - missing_since >= 30:
                        return None
                else:
                    missing_since = None
            except Exception:
                missing_since = None
            if deadline is not None and time.monotonic() >= max(deadline, reconcile_until or deadline):
                return None
            time.sleep(interval)

    def _execute_command(self, operation_id):
        import secrets
        import time
        with self.lock:
            record = self._read_command(operation_id)
            proxy = self.process_proxies.pop(operation_id, None)
            if record['status'] != 'queued':
                return
            session = record.get('kind') in ('python_session', 'mcp_session')
            authenticate = session or (not record['background'] and record.get('kind') in ('shell', 'python_cell'))
            proof_key = secrets.token_hex(32) if authenticate else None
            fields = {'result_proof_key': proof_key} if proof_key else {}
            record = self._update_command(operation_id, status='running', running_at=time.time(), **fields)
        name, uid = record['pod'], record['pod_uid']
        mode = 'docker' if record['docker_enabled'] else 'normal'
        deadline = 'background' if record['background'] and not record.get('time_limited') else str(record['timeout_seconds'])
        kind = 'session' if record.get('kind') == 'python_session' else 'command'
        limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
        frame_token = secrets.token_hex(32) if record['docker_enabled'] else None
        arguments = ['exec'] + (['-i'] if frame_token or proof_key or proxy else []) + [name, '-c', 'execution', '--'] + helper_command(
            'supervise', mode, kind, operation_id, record['run_id'], record['cwd'], deadline, uid, record['code'], str(limit))
        supervisor_input = []
        if proof_key:
            arguments.append('proof-stdin')
            supervisor_input.append(proof_key)
        if proxy:
            arguments.append('proxy-stdin')
            supervisor_input.append(proxy)

        arguments, bundle = self._prepare_exec(arguments)
        argv = self.backend.command + arguments

        def publish(output):
            with self.lock:
                self.live_output[operation_id] = output

        try:
            recover_output = False
            transport_timeout = None if deadline == 'background' else record['timeout_seconds'] + 180
            from control import START_LIMIT_SECONDS
            result_deadline = None if transport_timeout is None else time.monotonic() + START_LIMIT_SECONDS
            transport = drain_process(argv, self.backend.environment, limit, transport_timeout, publish,
                                      frame_token=frame_token, **({'input_prefix': bundle} if bundle else {}),
                                      **({'capture_tail': True} if record.get('notify_on_exit') else {}),
                                      input_data=''.join(line + '\n' for line in supervisor_input).encode() or None)
            if self._read_command(operation_id)['status'] == 'interrupted':
                return
            if record['docker_enabled'] and (transport.get('framed_result') is not None or not proof_key):
                outcome = transport.get('framed_result')
                if isinstance(outcome, dict) and outcome.get('forward_incomplete'):
                    transport['output']['truncated'] = True
                    recover_output = bool(outcome.get('saved_output'))
            else:
                # The launch deadline can expire while exec is still streaming.
                reconcile_until = time.monotonic() + 60 if result_deadline is not None else None
                outcome = self._await_normal_result(record, result_deadline, reconcile_until=reconcile_until)
                if self._read_command(operation_id)['status'] == 'interrupted':
                    return
                recover_output = transport['transport_timed_out'] or transport['exit_code'] != 0 or (
                    isinstance(outcome, dict) and outcome.get('forward_incomplete'))
            if (not isinstance(outcome, dict)
                    or outcome.get('operation_id') != operation_id or outcome.get('run_id') != record['run_id']
                    or outcome.get('status') not in ('completed', 'timed_out', 'stopped')
                    or not self._background_proof_valid(record, outcome)):
                transport['output']['truncated'] = True
                if self._fail_for_pod_memory(record, transport['output']):
                    return
                self._update_command(operation_id, status='interrupted', outcome='unknown', stop_pending=True,
                                     **transport['output'])
                if not record.get('time_limited'):
                    self._stop_untracked_command(record)
            else:
                left_auth = proof_key or frame_token
                self._finish_command(record, outcome, transport['output'],
                                     recover_output=recover_output,
                                     left_auth=left_auth.encode('ascii') if left_auth else None)
        except Exception as error:
            if self._read_command(operation_id)['status'] == 'interrupted':
                return
            if self._fail_for_pod_memory(record):
                return
            self._update_command(operation_id, status='interrupted', outcome='unknown', stop_pending=True,
                                 error_code='command_interrupted', message=str(error) or type(error).__name__)
            if not record.get('time_limited'):
                self._stop_untracked_command(record)
        finally:
            with self.lock:
                self.live_output.pop(operation_id, None)
                self.saved_previews.pop(operation_id, None)

    def _partial_output(self, record):
        import base64
        with self.lock:
            live = dict(self.live_output.get(record['operation_id'], {}))
        output = {'truncated': True}
        for stream in ('stdout', 'stderr'):
            choices = [value for value in (record.get(stream), live.get(stream)) if isinstance(value, str)]
            def length(value):
                try:
                    return len(base64.b64decode(value, validate=True))
                except ValueError:
                    return -1
            output[stream] = max(choices, key=length) if choices else ''
        if 'output_fetched_at' in live:
            output['output_fetched_at'] = live['output_fetched_at']
        return output

    def _output_chunk(self, record, stream, offset, timeout):
        import base64
        import json
        result = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
            helper_command('output', record['operation_id'], stream, str(offset), '262144'),
            check=False, timeout=timeout)
        if result.returncode != 0:
            raise RuntimeError('saved output unavailable')
        chunk = json.loads(result.stdout)
        data = base64.b64decode(chunk['data'], validate=True)
        if chunk['next_offset'] != offset + len(data) or (not data and not chunk['eof']):
            raise ValueError('invalid saved output chunk')
        return data, chunk['eof']

    def _refresh_saved_preview(self, record):
        import time
        operation = record['operation_id']
        with self.lock:
            if self._read_command(operation)['status'] != 'running':
                return
            state = self.saved_previews.get(operation)
            if state is None:
                limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
                state = self.saved_previews[operation] = dict(output=BoundedOutput(limit),
                    offsets={'stdout': 0, 'stderr': 0}, next_read=0, busy=False)
            if state['busy'] or time.monotonic() < state['next_read']:
                return
            state['busy'] = True
        try:
            for stream in ('stdout', 'stderr'):
                offset = state['offsets'][stream]
                if offset >= state['output'].limit:
                    continue
                data, _ = self._output_chunk(record, stream, offset, 2)
                state['output'].add(stream, data)
                state['offsets'][stream] += len(data)
            with self.lock:
                state['published'] = dict(state['output'].public(), output_fetched_at=time.time())
        except (OSError, ValueError, RuntimeError, TimeoutExpired, KeyError):
            pass
        finally:
            with self.lock:
                state['busy'] = False
                state['next_read'] = time.monotonic() + 2

    def _preview_saved_output(self, record, state):
        output, offsets = state['output'], state['offsets']
        for stream in ('stdout', 'stderr'):
            while True:
                data, eof = self._output_chunk(record, stream, offsets[stream], 5)
                offsets[stream] += len(data)
                output.add(stream, data)
                if offsets[stream] > output.limit:
                    raise ValueError('saved output exceeds limit')
                if eof:
                    break
        return output.public()

    def _saved_output(self, record, outcome, *, tolerate_missing=False):
        import base64
        import hashlib
        import time
        limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
        output = BoundedOutput(limit)
        fallback = self._partial_output(record) if tolerate_missing else None
        prefixes = outcome.get('saved_output')
        if record.get('docker_enabled') and not prefixes:
            raise ValueError('missing authenticated output lengths and hashes')
        if prefixes is not None:
            sizes = [prefixes[name]['bytes'] for name in ('stdout', 'stderr')]
            if any(type(size) is not int or size < 0 for size in sizes) or sum(sizes) > limit:
                raise ValueError('invalid saved output size')
        # The supervisor already reported a file it could not fully save: one read is worth trying,
        # but waiting for it to improve is not.
        unusable = bool(outcome.get('output_incomplete'))
        incomplete = unusable
        # The budget bounds how long a failing read is retried. Every chunk that was read restarts it,
        # because a large output takes many reads and must not run out of time while they succeed.
        deadline = time.monotonic() + OUTPUT_RETRY_SECONDS
        for stream in ('stdout', 'stderr'):
            data_so_far = bytearray()
            failed = False
            expected = prefixes[stream]['bytes'] if prefixes is not None else None
            while expected is None or len(data_so_far) < expected:
                try:
                    timeout = max(.001, min(15, deadline - time.monotonic()))
                    data, eof = self._output_chunk(record, stream, len(data_so_far), timeout)
                    data_so_far.extend(data if expected is None else data[:expected - len(data_so_far)])
                    if len(data_so_far) > limit:
                        raise ValueError('saved output exceeds limit')
                    deadline = time.monotonic() + OUTPUT_RETRY_SECONDS
                    if eof:
                        break
                except Exception:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or unusable:
                        if not tolerate_missing:
                            raise
                        failed = True
                        break
                    time.sleep(min(.5, remaining))
            if prefixes is not None and (len(data_so_far) != expected or
                    hashlib.sha256(data_so_far).hexdigest() != prefixes[stream]['sha256']):
                if not tolerate_missing:
                    raise ValueError('saved output does not match the command receipt')
                data_so_far.clear()
                failed = True
            if failed:
                incomplete = True
                try:
                    prior = base64.b64decode(fallback[stream], validate=True)
                except ValueError:
                    prior = b''
                if len(prior) > len(data_so_far):
                    data_so_far = bytearray(prior)
            output.add(stream, data_so_far)
        public = output.public()
        public['truncated'] |= incomplete or outcome.get('output_truncated', False)
        if incomplete:
            public['output_incomplete'] = True
        return public

    def _background_proof_valid(self, record, outcome):
        if not isinstance(outcome, dict) or not protocol_supported(
                outcome.get('protocol_version', LEGACY_HELPER_PROTOCOL)):
            return False
        proof = record.get('result_proof_key')
        if not record.get('background') or record.get('kind') == 'python_session':
            return True
        if not proof and not record.get('docker_enabled'):
            return not record.get('time_limited')
        with self.lock:
            key = proof.encode('ascii') if proof else self.left_result_keys.get(record['operation_id'])
        return verify_adopted_result(outcome, key)

    def _finish_command(self, record, outcome, output=None, *, allow_late=False, left_auth=None,
                        recover_output=False):
        operation_id = record['operation_id']
        proof_key = record.get('result_proof_key')
        if (record.get('kind') in ('python_session', 'mcp_session') and proof_key
                and not verify_adopted_result(outcome, proof_key.encode('ascii'))):
            raise ValueError('unverified session result')
        if record.get('docker_enabled') and (output is None or recover_output):
            key = proof_key.encode('ascii') if proof_key else left_auth or self.left_result_keys.get(operation_id)
            if not verify_adopted_result(outcome, key) or not outcome.get('saved_output'):
                output = dict(output or self._partial_output(record), truncated=True, output_incomplete=True)
                recover_output = False
        if output is None:
            try:
                output = self._saved_output(record, outcome, tolerate_missing=True)
            except Exception:
                output = dict(self._partial_output(record), output_incomplete=True)
        elif recover_output:
            output['truncated'] = True
            try:
                output = self._saved_output(record, outcome)
            except Exception:
                pass
        incomplete = output.pop('output_incomplete', False) or outcome.get('output_incomplete')
        if (record.get('kind') == 'python_cell' and
            (outcome['status'] in ('timed_out', 'stopped') or
             (outcome['status'] == 'completed' and outcome.get('exit_code') != 0))):
            try:
                self._stop_python_interpreter(record['session_operation_id'])
            except Exception:
                if not allow_late:
                    self._stop_matching_pod(record['scratch_space_id'], record['pod_uid'])
        left = outcome.get('left_running')
        if left is not None:
            if record.get('background') or left != operation_id + '.left':
                raise ValueError('invalid adopted operation ID')
            self._adopt_left(record, left, left_auth)
        if record.get('kind') == 'shell' and not record.get('background'):
            self._warn_outside_fold_scope(record, output)
        fields = {key: outcome[key] for key in ('exit_code', 'error_code', 'message', 'left_running') if key in outcome}
        if record.get('kind') == 'mcp_session' and outcome['status'] == 'completed' and not fields.get('error_code'):
            from mcp_session import SPAWN_PROCESS_LIMIT_EXIT
            limit = record.get('process_limit')
            if fields.get('exit_code') == SPAWN_PROCESS_LIMIT_EXIT and type(limit) is int and limit > 0:
                fields.update(error_code='pod_process_limit', message=_pod_process_limit_message(limit))
        if output.get('truncated') and not fields.get('message') and incomplete:
            fields['message'] = 'Output was lost to a Runner restart or a full disk'
        if outcome['status'] == 'timed_out':
            fields['stop_reason'] = 'deadline'
        elif outcome['status'] == 'stopped':
            reason = self._read_command(operation_id).get('requested_stop_reason', 'stopped')
            fields['stop_reason'] = reason
            if reason == 'deadline':
                outcome = dict(outcome, status='timed_out')
        if 'protocol_version' in outcome:
            fields['helper_protocol'] = outcome['protocol_version']
        if record.get('notify_on_exit') and isinstance(outcome.get('output_tail'), str):
            fields['output_tail'] = outcome['output_tail']
        if allow_late:
            fields.update(outcome='known', stop_pending=False)
        self._update_command(operation_id, allow_late=allow_late, status=outcome['status'], **(output | fields))
        if record.get('background'):
            return
        try:
            self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                              helper_command('forget', operation_id, record['pod_uid']), check=False, timeout=5)
        except Exception:
            pass

    def _warn_outside_fold_scope(self, record, output):
        """Append Fold Scope warnings (#1448) to a foreground command's output.

        Never fails the command: any helper problem leaves the output unchanged.
        """
        import fold_scope
        own = fold_scope.own_directory(record.get('cwd'))
        if own is None:
            return
        try:
            result = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                       helper_command('foldscope'), check=False, timeout=FOLD_SCOPE_SECONDS)
            found = fold_scope.read_listing(result) if result.returncode == 0 else None
            if found is None:
                log.debug('fold scope listing unavailable pod=%s', record.get('pod'))
                return
            with self.lock:
                # One set per Task Pod; a Runner restart forgets it and may warn once more.
                warned = self.fold_warned.setdefault(record.get('pod_uid') or record['pod'], set())
                if len(self.fold_warned) > 1024:
                    self.fold_warned.pop(next(iter(self.fold_warned)))
                text = fold_scope.notice(found, own, warned)
            if text:
                fold_scope.append_to_stdout(output, text)
        except Exception as error:
            log.debug('fold scope warning skipped pod=%s error=%s', record.get('pod'), error)

    def _adopt_left(self, record, operation_id, left_auth=None):
        import time
        from control import save
        scratch = record['scratch_space_id']
        if record.get('docker_enabled') and not left_auth:
            raise ValueError('adopted Docker process requires authenticated result tracking')
        with self._space_lock(scratch):
            self._ensure_journal_index()
            path = self._command_path(operation_id)
            with self.lock:
                if path.exists():
                    return
                adopted = {key: record[key] for key in ('scratch_space_id', 'run_id', 'pod', 'pod_uid',
                           'docker_enabled', 'cwd', 'result_proof_key', 'command_slots', 'helper_protocol', 'persistent_stop') if key in record}
                adopted.update(operation_id=operation_id, status='running', background=True,
                               kind='left', accepted_at=time.time(), running_at=time.time())
                save(path, adopted)
                self.journal_index.setdefault(scratch, set()).add(path.name)
                self.journal_metadata[path.name] = self._prune_metadata(adopted)
                if left_auth:
                    self.left_result_keys[operation_id] = left_auth
        self._watch_background(adopted)

    def _resume_command(self, operation_id):
        import json
        import time
        record = self._read_command(operation_id)
        deadline = None
        if not record.get('background') and record.get('kind') != 'python_session':
            remaining = record.get('running_at', record.get('accepted_at', time.time())) + record['timeout_seconds'] + 180 - time.time()
            deadline = time.monotonic() + max(30, remaining)
        try:
            while deadline is None or time.monotonic() < deadline:
                if self._read_command(operation_id)['status'] != 'running':
                    return
                try:
                    pod = self._get('pod', record['pod'])
                    if (not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']
                            or pod.get('status', {}).get('phase') in ('Failed', 'Succeeded')):
                        self._update_command(operation_id, status='interrupted', outcome='unknown')
                        return
                    claim = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                              helper_command('claim', operation_id, record['pod_uid'], 'recover'), check=False, timeout=5)
                    if claim.returncode != 0:
                        raise RuntimeError('claim unavailable')
                    created = json.loads(claim.stdout)['created']
                    if type(created) is not bool:
                        raise ValueError('invalid claim response')
                    if created:
                        if record.get('kind') == 'left' and record.get('docker_enabled'):
                            self._update_command(operation_id, status='interrupted', outcome='unknown', stop_pending=True)
                            self._stop_untracked_command(record)
                            return
                        self._update_command(operation_id, status='cancelled', outcome='not_started')
                        return
                    break
                except Exception:
                    time.sleep(5 if record.get('background') else 2)
            outcome = self._await_normal_result(record, deadline, publish_saved=True)
            if self._read_command(operation_id)['status'] != 'running':
                return
            if (isinstance(outcome, dict) and outcome.get('operation_id') == operation_id
                    and outcome.get('run_id') == record['run_id']
                    and outcome.get('status') in ('completed', 'timed_out', 'stopped')):
                self._finish_command(record, outcome)
            else:
                with self.lock:
                    output = dict(self.live_output.get(operation_id, {'stdout': '', 'stderr': ''}))
                output['truncated'] = True
                if self._fail_for_pod_memory(record, output):
                    return
                self._update_command(operation_id, status='interrupted', outcome='unknown', stop_pending=True, **output)
                self._stop_untracked_command(record)
        except Exception as error:
            if self._read_command(operation_id)['status'] == 'running' and not self._fail_for_pod_memory(record):
                self._update_command(operation_id, status='interrupted', outcome='unknown', stop_pending=True,
                                     error_code='command_interrupted', message=str(error) or type(error).__name__)
                self._stop_untracked_command(record)
        finally:
            with self.lock:
                self.live_output.pop(operation_id, None)

    def _pod_oom_killed(self, record, wait_seconds=15):
        """Whether the command's Task Pod ended because its memory cgroup killed the sandbox.

        Under gVisor one command over the Pod memory limit makes the host kill the whole
        sandbox, so exec only sees a dropped stream. Kubelet reports that end as an
        `OOMKilled` execution container; nothing in the Pod survived, so the stop is confirmed.
        """
        import time
        deadline = time.monotonic() + wait_seconds
        while True:
            try:
                pod = self._get('pod', record['pod'])
            except Exception:
                pod = None
            if not pod or pod.get('metadata', {}).get('uid') != record.get('pod_uid'):
                # The Pod is gone; the watch saw how it ended, if it saw it end.
                if hasattr(type(self.backend), 'pod_end_reason'):
                    return self.backend.pod_end_reason(record.get('pod_uid')) == 'oom'
                return False
            execution = next((c for c in pod.get('status', {}).get('containerStatuses', [])
                              if c.get('name') == 'execution'), {})
            terminated = (execution.get('state', {}).get('terminated')
                          or execution.get('lastState', {}).get('terminated') or {})
            if terminated:
                return terminated.get('reason') == 'OOMKilled'
            if time.monotonic() >= deadline:
                return False
            time.sleep(1)

    def _fail_for_pod_memory(self, record, output=None):
        """Record a confirmed failure when the Task Pod was OOM-killed; returns whether it did."""
        if not record.get('pod') or not self._pod_oom_killed(record):
            return False
        self._update_command(record['operation_id'], status='failed', outcome='unknown', stop_pending=False,
                             exit_code=137, stop_reason='pod_oom', error_code='memory_limit_exceeded',
                             message=POD_OOM_MESSAGE,
                             **(output or {}))
        return True

    def _stop_untracked_command(self, record):
        import uuid
        operation_id = record['operation_id']
        base = operation_id[:-5] if operation_id.endswith('.left') else operation_id
        gate = self.command_stop_locks[uuid.UUID(base).int % len(self.command_stop_locks)]
        with gate:
            current = self._read_command(operation_id)
            if current.get('status') not in ('interrupted', 'failed') or not current.get('stop_pending'):
                return
            self._stop_untracked_command_locked(current)

    def _stop_untracked_command_locked(self, record):
        import time
        try:
            pod = self._get('pod', record['pod'])
        except Exception:
            return
        if not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']:
            return
        try:
            self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                              helper_command('stop', record['operation_id']),
                              **({'timeout': BACKGROUND_POLL_SECONDS} if record['status'] == 'failed' else {}))
            with self.lock:
                current = self._read_command(record['operation_id'])
                if current.get('status') in ('interrupted', 'failed'):
                    self._update_command(record['operation_id'], status=current['status'], stop_pending=False,
                                         terminal_at=current['terminal_at'])
        except Exception:
            with self.lock:
                latest = self._read_command(record['operation_id'])
                if latest.get('status') not in ('interrupted', 'failed') or not latest.get('stop_pending'):
                    return
                since = latest.get('stop_failure_at')
                if since is None:
                    since = time.time()
                    self._update_command(record['operation_id'], status=latest['status'], stop_failure_at=since,
                                         terminal_at=latest['terminal_at'])
                if time.time() < since + STOP_RETRY_SECONDS:
                    return
            try:
                if self.command_result(record['operation_id'], retry_stop=False)['status'] not in ('interrupted', 'failed'):
                    return
                current = self._get('pod', record['pod'])
            except Exception:
                return
            if not current or current.get('metadata', {}).get('uid') != record['pod_uid']:
                return
            try:
                if record.get('docker_enabled'):
                    fence = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                              helper_command('claim', record['operation_id'], record['pod_uid']),
                                              timeout=5)
                    import json
                    if json.loads(fence.stdout)['created'] is True:
                        self._update_command(record['operation_id'], status=record['status'], stop_pending=False)
                        return
                self._stop_matching_pod(record['scratch_space_id'], record['pod_uid'])
            except Exception:
                self._mark_space_unconfirmed(record['scratch_space_id'])

    def _stop_python_interpreter(self, operation_id):
        import time
        # From here until the Pod shows a terminal result the interpreter is on its way out, and
        # `_start_python` must not hand the session to a new cell.
        self._update_command(operation_id, interpreter_stopping=True)
        result = self.stop_background(operation_id)
        # The Pod's own result is the evidence: a session watcher resumed after a Runner restart polls only
        # every few seconds and then reads saved output, and must not decide whether the stop worked. An
        # accepted stop request proves nothing by itself, so without a terminal result the limit ends in
        # stop_failed and the Pod is deleted.
        deadline = time.monotonic() + PYTHON_STOP_SECONDS
        while True:
            status = result.get('status')
            if status in ('completed', 'timed_out', 'stopped', 'cancelled'):
                return
            if status == 'interrupted':
                raise ExecutionPodError('stop_failed', 'Python interpreter termination could not be confirmed')
            outcome = self._interpreter_outcome(operation_id)
            if outcome in ('completed', 'timed_out', 'stopped'):
                return
            if outcome == 'termination_unconfirmed' or time.monotonic() >= deadline:
                raise ExecutionPodError('stop_failed', 'Python interpreter termination could not be confirmed')
            time.sleep(.25)
            result = self.command_result(operation_id)

    def _interpreter_outcome(self, operation_id):
        """Read the status the Pod recorded for a Python session, or None while it is unavailable."""
        import json
        record = self._read_command(operation_id)
        if record.get('docker_enabled'):
            # Docker mode never trusts a result file; its journal comes from the authenticated frame.
            return None
        try:
            observed = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                         helper_command('result', operation_id), check=False, timeout=5)
            if observed.returncode != 0:
                return None
            outcome = json.loads(observed.stdout)
        except Exception:
            return None
        if (isinstance(outcome, dict) and outcome.get('operation_id') == operation_id
                and outcome.get('run_id') == record.get('run_id')):
            return outcome.get('status')
        return None

    def cancel_run(self, scratch_space_id, run_id):
        import json
        from control import scratch_resource_name
        scratch_resource_name(scratch_space_id)
        if not isinstance(run_id, str) or not run_id:
            raise ValueError('run_id must be a nonempty string')
        with self._space_lock(scratch_space_id):
            with self.lock:
                queue = self.queues.get(scratch_space_id)
            if queue:
                queue.cancel_waiting(run_id)
            failures = []
            for path in self._space_journal_paths(scratch_space_id):
                try:
                    record = json.loads(path.read_bytes())
                except FileNotFoundError:
                    continue
                if (record.get('scratch_space_id') == scratch_space_id and record.get('run_id') == run_id
                        and not record.get('background') and (record.get('status') in ('queued', 'running')
                            or (record.get('status') == 'interrupted' and record.get('docker_enabled')))):
                    try:
                        self._stop_command(record['operation_id'])
                    except Exception as error:
                        failures.append(str(error) or type(error).__name__)
            if failures:
                raise ExecutionPodError('stop_failed', '; '.join(failures))
        return {'cancelled_waiting': True}

    def stop_command(self, operation_id):
        """Stop one foreground command; the Run's other commands keep running."""
        record = self._read_command(operation_id)
        if record.get('background'):
            raise ExecutionPodError('invalid_request', 'Use the Background process stop for this operation')
        with self._space_lock(record['scratch_space_id']):
            return self._stop_command(operation_id)

    def stop_run(self, scratch_space_id, run_id, kinds=None, *, seal_sessions=False, reason='stopped'):
        result = self._stop_run(scratch_space_id, run_id, kinds, seal_sessions=seal_sessions,
                                reason=reason)
        if kinds is None or 'mcp_session' in kinds:
            # The Run's browser is an `mcp_session` command, which the stop above has ended; its
            # state is discarded here (the server reads it with /v2/browser/stop first when it can).
            try:
                self._browser_runs_path(run_id).unlink(missing_ok=True)
            except ValueError:
                pass
        return result

    def _stop_run(self, scratch_space_id, run_id, kinds=None, *, seal_sessions=False, reason='stopped'):
        import json
        import time
        from control import scratch_resource_name
        scratch_resource_name(scratch_space_id)
        if reason not in ('stopped', 'run_cancelled', 'run_authority_revoked'):
            raise ValueError('invalid Run stop reason')
        if not isinstance(run_id, str) or not run_id or len(run_id) > 256 or '\x00' in run_id:
            raise ValueError('invalid run_id')
        if kinds is None or seal_sessions:
            # A start already on the wire may arrive after the stop. Fence it
            # under the same Space lock as admission, including across restarts.
            from control import save
            with self._space_lock(scratch_space_id):
                self._ensure_journal_index()
                path = self._session_stop_path(scratch_space_id, run_id)
                prior = json.loads(path.read_bytes()) if path.exists() else {}
                save(path, {'scratch_space_id': scratch_space_id,
                            'all_commands': kinds is None or prior.get('all_commands', False)})
                with self.lock:
                    self.session_index.setdefault(scratch_space_id, set()).add(path.name)
        stopped, resolved, first_seen = set(), set(), {}
        deadline = time.monotonic() + 60
        while True:
            active, failures = [], []
            with self._space_lock(scratch_space_id):
                for path in self._space_journal_paths(scratch_space_id):
                    try:
                        record = json.loads(path.read_bytes())
                    except FileNotFoundError:
                        continue
                    operation = record['operation_id']
                    if (record.get('scratch_space_id') != scratch_space_id or record.get('run_id') != run_id
                            or operation in resolved or not background_end_pending(record) or
                            record.get('status') not in ('queued', 'running', 'interrupted')
                            or (kinds is not None and record.get('kind') not in kinds)):
                        continue
                    active.append(operation)
                    self._update_command(operation, status=record['status'],
                                         requested_stop_reason=record.get('requested_stop_reason', reason))
                    if (record.get('background') or record.get('kind') in RUN_SESSION_KINDS) and record.get('pod_uid'):
                        pod = self._get('pod', record['pod'])
                        uid = pod.get('metadata', {}).get('uid') if pod else None
                        if uid and uid != record['pod_uid']:
                            self._update_command(operation, status=record['status'] if record['status'] == 'failed' else 'interrupted',
                                                 stop_pending=False,
                                                 run_stop_confirmed=True, stop_reason='pod_lost', terminal_at=time.time())
                            resolved.add(operation)
                            continue
                    if record.get('time_limited') and record['status'] == 'interrupted':
                        self.command_result(operation, retry_stop=False)
                        record = self._read_command(operation)
                        if not background_end_pending(record):
                            resolved.add(operation)
                            continue
                    if record.get('status') == 'interrupted' and not record.get('docker_enabled'):
                        try:
                            first_seen.setdefault(operation, time.monotonic())
                            done, signaled = self._stop_interrupted_run_process(
                                record, operation in stopped, time.monotonic() - first_seen[operation])
                            if signaled:
                                stopped.add(operation)
                            if done:
                                self._update_command(operation, status=record['status'], stop_pending=False,
                                                     run_stop_confirmed=True, stop_reason=reason, terminal_at=time.time())
                                resolved.add(operation)
                        except Exception as error:
                            failures.append(str(error) or type(error).__name__)
                        continue
                    if operation in stopped and record.get('status') != 'interrupted' and not record.get('time_limited'):
                        continue
                    try:
                        response = self._stop_command(operation, reason=reason)
                        stopped.add(operation)
                        if isinstance(response, dict) and response.get('status') in ('completed', 'stopped', 'cancelled', 'timed_out', 'interrupted'):
                            resolved.add(operation)
                    except Exception as error:
                        failures.append(str(error) or type(error).__name__)
                if failures:
                    raise ExecutionPodError('stop_failed', '; '.join(failures))
            if not active or all(operation in resolved for operation in active):
                # Re-scan after a signal: a foreground process may have adopted
                # descendants while its result was being published.
                if active:
                    continue
                return {'stopped': sorted(stopped)}
            if time.monotonic() >= deadline:
                raise ExecutionPodError('stop_failed', 'Run processes did not confirm termination')
            time.sleep(.1)

    def _stop_interrupted_run_process(self, record, signaled, elapsed):
        import json
        pod = self._get('pod', record['pod'])
        if not pod or pod.get('metadata', {}).get('uid') != record.get('pod_uid'):
            return True, signaled
        operation = record['operation_id']
        result = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                   helper_command('running', operation), check=False, timeout=5)
        if result.returncode != 0:
            raise RuntimeError('Could not confirm interrupted process state')
        running = json.loads(result.stdout).get('running')
        if type(running) is not bool:
            raise ValueError('Invalid interrupted process state')
        if running:
            if not signaled:
                self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                  helper_command('stop', operation), timeout=5)
            return False, True
        if signaled:
            return True, True
        claim = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                  helper_command('claim', operation), check=False, timeout=5)
        if claim.returncode != 0:
            raise RuntimeError('Could not fence interrupted process startup')
        created = json.loads(claim.stdout).get('created')
        if type(created) is not bool:
            raise ValueError('Invalid interrupted process claim')
        return created or elapsed >= 10, False

    def background_ended(self, scratch_space_id, run_id, operation_id, pod_uid=None):
        """Prove the original Pod terminated or its supervisor reaped the last descendant."""
        import json
        from control import scratch_resource_name

        name = scratch_resource_name(scratch_space_id)
        left = operation_id + '.left'
        token = None
        # The adopted process can outlive the parent journal's retention window.
        for candidate in (operation_id, left):
            try:
                record = self._read_command(candidate)
            except ExecutionPodError as error:
                if error.code != 'command_not_found':
                    raise
                continue
            if record.get('scratch_space_id') != scratch_space_id or record.get('run_id') != run_id:
                return {'ended': False}
            original_uid = record.get('pod_uid')
            if pod_uid and pod_uid != original_uid:
                return {'ended': False}
            pod_uid = original_uid
            token = record.get('result_proof_key')
            if token:
                break
        if not isinstance(pod_uid, str) or not pod_uid:
            return {'ended': False}
        # Only confirmed termination writes this trusted, Space-scoped record.
        state = self._read_space_state_by_name(name) or {}
        if pod_uid in state.get('terminated_pods', []):
            return {'ended': True}
        pod = self._get('pod', name)
        current_uid = pod.get('metadata', {}).get('uid') if pod else None
        if not isinstance(current_uid, str) or not current_uid:
            return {'ended': False}
        if current_uid != pod_uid:
            return {'ended': True}

        if not token:
            return {'ended': False}
        evidence = self.backend.kube(['exec', name, '-c', 'execution', '--'] +
                                     helper_command('result', left), check=False, timeout=5)
        if evidence.returncode != 0:
            return {'ended': False}
        outcome = json.loads(evidence.stdout)
        # Only the out-of-chroot supervisor knows the token. It emits a
        # signed terminal result after waitpid/children report no descendants.
        return {'ended': bool(isinstance(outcome, dict)
                              and outcome.get('operation_id') == left and outcome.get('run_id') == run_id
                              and outcome.get('status') in ('completed', 'stopped', 'timed_out')
                              and verify_adopted_result(outcome, token.encode('ascii')))}

    def background_processes(self, scratch_space_id):
        import json
        import time
        from control import scratch_resource_name

        scratch_resource_name(scratch_space_id)
        result = []
        terminal = {'completed', 'timed_out', 'stopped', 'cancelled', 'failed', 'interrupted'}
        for path in self._space_journal_paths(scratch_space_id):
            try:
                record = json.loads(path.read_bytes())
            except FileNotFoundError:
                continue
            if (record.get('scratch_space_id') == scratch_space_id and record.get('background')
                    and record.get('kind') != 'python_session'):
                finished = record.get('terminal_at') or record.get('accepted_at')
                if record.get('status') in terminal and finished and time.time() - finished > 7 * 86400:
                    continue
                status = ('running' if record.get('time_limited') and record['status'] == 'interrupted'
                          and background_end_pending(record) else record['status'])
                item = {key: record[key] for key in ('operation_id', 'scratch_space_id', 'run_id',
                        'background', 'outcome', 'exit_code', 'truncated', 'error_code', 'message', 'stop_reason')
                        if key in record}
                result.append(dict(item, status=status))
        return {'processes': sorted(result, key=lambda item: item['operation_id'])}

    def _mcp_exec(self, record, action, *args, data=None, timeout=10):
        pod = self._get('pod', record['pod'])
        if not pod or pod.get('metadata', {}).get('uid') != record.get('pod_uid'):
            raise ExecutionPodError('pod_interrupted', 'The original Execution Pod is unavailable')
        mode = 'docker' if record.get('docker_enabled') else 'normal'
        return self.backend.kube(['exec', '-i', record['pod'], '-c', 'execution', '--'] +
            helper_command('chroot', mode, '/scratch-system/image-root/rootfs', '.',
                           *guest_helper_command('mcp_session', action, *args, static=rust_pod(pod))), data=data, check=False, timeout=timeout)

    def start_mcp(self, request):
        import json
        import shlex
        import time
        operation = request['operation_id']
        self._command_path(operation)
        config = {key: request[key] for key in ('install', 'command', 'env', 'plugin_data')}
        if (not isinstance(config['install'], str) or '\x00' in config['install']
                or not isinstance(config['command'], list) or not config['command']
                or any(not isinstance(value, str) or not value or '\x00' in value for value in config['command'])
                or not isinstance(config['env'], dict)
                or any(not isinstance(k, str) or not isinstance(v, str) or not k or '=' in k or '\x00' in k + v
                       for k, v in config['env'].items())
                or not isinstance(config['plugin_data'], str)
                or (config['plugin_data'].startswith('/') and config['plugin_data'] != '/scratch'
                    and not config['plugin_data'].startswith('/scratch/'))
                or '..' in config['plugin_data'].split('/') or '\x00' in config['plugin_data']):
            raise ValueError('invalid MCP start request')
        socket_path = '/run/aidash/mcp-' + operation + '.sock'
        from control import scratch_resource_name
        pod = self._get('pod', scratch_resource_name(request['scratch_space_id']))
        script = shlex.join(guest_helper_command('mcp_session', 'serve', socket_path,
                            json.dumps(config, separators=(',', ':')), static=rust_pod(pod or {})))
        command = {'operation_id': operation, 'scratch_space_id': request['scratch_space_id'],
                   'run_id': request['run_id'], 'background': True, 'code': 'exec ' + script,
                   'proxy_credential': request.get('proxy_credential')}
        deadline = time.monotonic() + 300
        status = self.submit_command(command, kind='mcp_session')
        self._check_background_start(status)
        while time.monotonic() < deadline:
            status = self.command_result(operation)
            self._check_background_start(status)
            if status.get('status') not in ('queued', 'running'):
                break
            record = self._read_command(operation)
            try:
                result = self._mcp_exec(record, 'ping', socket_path, timeout=5)
                if result.returncode == 0 and json.loads(result.stdout).get('ready') is True:
                    return {'operation_id': operation}
            except Exception:
                pass
            time.sleep(.5)
        try:
            self.stop_background(operation)
        except Exception:
            pass
        raise ExecutionPodError('mcp_start_failed', 'MCP process did not become ready')

    def call_mcp(self, request):
        import json
        operation, message, timeout = request['operation_id'], request['message'], request['timeout_seconds']
        if not isinstance(message, dict) or type(timeout) is not int or not 1 <= timeout <= 3600:
            raise ValueError('invalid MCP call')
        data = json.dumps(message, separators=(',', ':'), ensure_ascii=False).encode()
        if len(data) > 4 * 1048576:
            raise ValueError('MCP message exceeds 4 MiB')
        record = self._read_command(operation)
        if record.get('kind') != 'mcp_session' or record.get('status') not in ('running', 'queued'):
            raise ExecutionPodError('mcp_unavailable', 'MCP session is not running')
        with self.lock:
            lock = self.mcp_locks.setdefault(operation, Lock())
        if not lock.acquire(blocking=False):
            raise ExecutionPodError('mcp_busy', 'An MCP call is already in flight')
        try:
            socket_path = '/run/aidash/mcp-' + operation + '.sock'
            try:
                result = self._mcp_exec(record, 'call', socket_path, str(timeout), data=data + b'\n', timeout=timeout + 10)
            except Exception:
                raise ExecutionPodError('mcp_call_failed', 'MCP call outcome is unknown') from None
            if result.returncode:
                raise ExecutionPodError('mcp_call_failed', 'MCP call outcome is unknown')
            response = json.loads(result.stdout)
            if not isinstance(response.get('message'), dict):
                raise ExecutionPodError('mcp_call_failed', 'Invalid MCP response')
            return response
        finally:
            lock.release()

    def stop_preview(self, operation_id):
        """Stop an admitted Live preview or durably refuse its future admission."""
        import time
        from control import save

        if not isinstance(operation_id, str) or operation_id.endswith('.left'):
            raise ValueError('canonical operation UUID required')
        path = self._command_path(operation_id)
        self._ensure_journal_index()
        while True:
            # Use the same lock as the final submit check and journal write, so
            # a start still looking up its Pod cannot slip past a successful stop.
            with self.lock:
                try:
                    record = self._read_command(operation_id)
                except ExecutionPodError as error:
                    if error.code != 'command_not_found':
                        raise
                    record = {'operation_id': operation_id, 'kind': 'preview',
                              'status': 'refused', 'terminal_at': time.time()}
                    save(path, record)
                    self.journal_index.setdefault(None, set()).add(path.name)
                    self.journal_metadata[path.name] = self._prune_metadata(record)
                if record.get('kind') != 'preview':
                    raise ExecutionPodError('command_conflict', 'Operation ID does not belong to a Live preview')
                if record['status'] == 'refused':
                    return {'operation_id': operation_id, 'status': 'cancelled', 'outcome': 'not_started'}
            try:
                return self.stop_background(operation_id)
            except ExecutionPodError as error:
                if error.code != 'command_not_found':
                    raise
                # Cleanup removed the record between reads. Recheck and fence
                # a future submission before acknowledging the stop.

    def stop_mcp(self, operation_id):
        if self._read_command(operation_id).get('kind') != 'mcp_session':
            raise ExecutionPodError('mcp_unavailable', 'MCP session does not exist')
        return self.stop_background(operation_id)

    def stop_mcp_run(self, scratch_space_id, run_id):
        """Stop every stdio MCP session of a Run, as `stop_python` does for its Python session.

        The server stops the sessions it knows by id; this also reaches one whose start it lost
        track of (a dropped or timed-out start). It is the Run stop limited to MCP sessions, so an
        interrupted session counts as stopped only on the same evidence: its Pod was replaced, or
        the Pod shows no process of it. Other Background processes of the Run keep running."""
        return self.stop_run(scratch_space_id, run_id, kinds=('mcp_session',))

    # --- Agent Browser (ADR 0163): one headed Chromium per Run, supervised inside the Pod by
    # the browser supervisor as the Run's `mcp_session` command, so a Run stop ends it like any MCP session.

    def _browser_runs_path(self, run_id):
        import re
        if not isinstance(run_id, str) or not re.fullmatch(r'[A-Za-z0-9_-]{1,64}', run_id):
            raise ValueError('invalid run_id')
        directory = self.backend.root / 'browser-runs'
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        return directory / (run_id + '.json')

    def _browser_record(self, run_id):
        """The running browser session command of a Run, or `browser_unavailable`."""
        import json
        try:
            link = json.loads(self._browser_runs_path(run_id).read_bytes())
        except FileNotFoundError:
            raise ExecutionPodError('browser_not_started', 'The Run has no browser') from None
        try:
            record = self._read_command(link['operation_id'])
        except (KeyError, ValueError, ExecutionPodError):
            raise ExecutionPodError('browser_unavailable', 'The Run has no browser') from None
        if record.get('kind') != 'mcp_session' or record.get('run_id') != run_id \
                or record.get('status') not in ('running', 'queued'):
            raise ExecutionPodError('browser_unavailable', 'The Run has no browser')
        return record

    def _browser_exec(self, record, action, *args, data=None, timeout=15):
        """Run browser control inside the Pod's command root, as every Run command does."""
        pod = self._get('pod', record['pod'])
        if not pod or pod.get('metadata', {}).get('uid') != record.get('pod_uid'):
            raise ExecutionPodError('pod_interrupted', 'The original Execution Pod is unavailable')
        mode = 'docker' if record.get('docker_enabled') else 'normal'
        return self.backend.kube(['exec', '-i', record['pod'], '-c', 'execution', '--'] +
            helper_command('chroot', mode, '/scratch-system/image-root/rootfs', '.',
                           *browser_command('ctl'), action, record['run_id'], *args), data=data, check=False, timeout=timeout)

    def start_browser(self, request):
        import re
        operation, run_id = request.get('operation_id'), request.get('run_id')
        scratch, credential = request.get('scratch_space_id'), request.get('proxy_credential')
        state = request.get('storage_state')
        self._command_path(operation)
        runs_path = self._browser_runs_path(run_id)
        if (not isinstance(scratch, str) or not scratch
                or not isinstance(credential, str) or not re.fullmatch(r'[A-Za-z0-9._-]{1,512}', credential)
                or (state is not None and (not isinstance(state, dict) or not isinstance(state.get('cookies', []), list)
                                           or not isinstance(state.get('origins', []), list)))):
            raise ValueError('invalid browser start request')
        with self.lock:
            if run_id in self.browser_starts:
                # A retried start (its caller lost the answer) must not start a second browser.
                raise ExecutionPodError('browser_starting', 'The browser is still starting')
            self.browser_starts.add(run_id)
        try:
            return self._start_browser(run_id, operation, scratch, credential, state, runs_path)
        finally:
            with self.lock:
                self.browser_starts.discard(run_id)

    def _start_browser(self, run_id, operation, scratch, credential, state, runs_path):
        import json
        import secrets
        import shlex
        import time
        try:
            self._browser_record(run_id)
            link = json.loads(runs_path.read_bytes())
        except (ExecutionPodError, KeyError, ValueError):
            link = None
        if link is not None:
            if 'handover_port' in link:
                # Start is idempotent per Run: the running browser answers again and storage_state is ignored.
                return {key: link[key] for key in ('handover_port', 'handover_token', 'display')}
            # A start no longer running here (the Runner restarted) left it half started: replace it.
            self._abandon_browser(run_id, link['operation_id'])
        refresh = getattr(self.backend, 'ensure_v2_network_policy', None)
        if refresh is not None:
            refresh()
        handover_port = self.config.get('handover_port') or int(__import__('os').environ.get('AIDASH_HANDOVER_PORT', '6080'))
        # Only this Runner knows the token before the Pod does; the Pod learns it with the state.
        token = secrets.token_urlsafe(32)
        command = {'operation_id': operation, 'scratch_space_id': scratch, 'run_id': run_id, 'background': True,
                   'code': 'exec ' + shlex.join((*browser_command('session'), run_id)),
                   'proxy_credential': credential}
        self.submit_command(command, kind='mcp_session')
        from control import save
        save(runs_path, {'operation_id': operation, 'scratch_space_id': scratch})
        deadline = time.monotonic() + 180
        try:
            record = self._read_command(operation)
            prepared = self._browser_exec(record, 'prepare', data=json.dumps(
                {'token': token, 'handover_port': handover_port, 'storage_state': state}).encode(), timeout=30)
            if prepared.returncode != 0:
                raise ExecutionPodError('browser_start_failed', 'The browser could not be prepared')
            while time.monotonic() < deadline:
                if self.command_result(operation).get('status') not in ('queued', 'running'):
                    break
                observed = self._browser_exec(self._read_command(operation), 'status', timeout=10)
                if observed.returncode == 0:
                    status = json.loads(observed.stdout)
                    if status.get('state') == 'ready':
                        answer = {'handover_port': handover_port, 'handover_token': token, 'display': status['display']}
                        save(runs_path, {'operation_id': operation, 'scratch_space_id': scratch, **answer})
                        return answer
                    if status.get('state') == 'failed':
                        raise ExecutionPodError('browser_start_failed', 'The browser could not start: ' + str(status.get('error')))
                time.sleep(.5)
        except Exception:
            self._abandon_browser(run_id, operation)
            raise
        self._abandon_browser(run_id, operation)
        raise ExecutionPodError('browser_start_failed', 'The browser did not become ready')

    def _abandon_browser(self, run_id, operation):
        try:
            self.stop_background(operation)
        except Exception:
            pass
        try:
            self._browser_runs_path(run_id).unlink(missing_ok=True)
        except Exception:
            pass

    def call_browser(self, request):
        import json
        import re
        run_id, tool, arguments = request.get('run_id'), request.get('tool'), request.get('arguments', {})
        timeout = request.get('timeout_seconds', 120)
        if (not isinstance(tool, str) or not re.fullmatch(r'browser_[a-z_]{1,64}', tool)
                or not isinstance(arguments, dict) or type(timeout) is not int or not 1 <= timeout <= 600):
            raise ValueError('invalid browser call')
        data = json.dumps({'tool': tool, 'arguments': arguments}, separators=(',', ':'), ensure_ascii=False).encode()
        if len(data) > 4 * 1048576:
            raise ValueError('browser call exceeds 4 MiB')
        record = self._browser_record(run_id)
        with self.lock:
            lock = self.mcp_locks.setdefault('browser:' + run_id, Lock())
        if not lock.acquire(blocking=False):
            raise ExecutionPodError('browser_busy', 'A browser call is already in flight')
        try:
            try:
                result = self._browser_exec(record, 'call', str(timeout), data=data, timeout=timeout + 15)
            except Exception:
                raise ExecutionPodError('browser_call_failed', 'The browser call outcome is unknown') from None
            if result.returncode:
                raise ExecutionPodError('browser_call_failed', 'The browser call outcome is unknown')
            response = json.loads(result.stdout)
            if not isinstance(response.get('content'), list) or type(response.get('is_error')) is not bool:
                raise ExecutionPodError('browser_call_failed', 'Invalid browser response')
            return {'content': response['content'], 'is_error': response['is_error']}
        finally:
            lock.release()

    def browser_state(self, run_id):
        """The browser's storage state. It is a secret: nothing here logs or journals it."""
        import json
        record = self._browser_record(run_id)
        try:
            result = self._browser_exec(record, 'state', timeout=90)
        except Exception:
            raise ExecutionPodError('browser_state_failed', 'The browser state could not be read') from None
        if result.returncode:
            raise ExecutionPodError('browser_state_failed', 'The browser state could not be read')
        state = json.loads(result.stdout).get('storage_state')
        if not isinstance(state, dict):
            raise ExecutionPodError('browser_state_failed', 'The browser state could not be read')
        return {'storage_state': state}

    def browser_address(self, scratch_space_id, run_id):
        """The Execution Pod IP of a Run's browser, for the handover screen. `browser_unavailable`
        (HTTP 404) unless this Run has a running browser in that Scratch Space's current Pod."""
        record = self._browser_record(run_id)
        if record.get('scratch_space_id') != scratch_space_id:
            raise ExecutionPodError('browser_unavailable', 'The Run has no browser')
        pod = self._get('pod', record['pod'])
        address = ((pod or {}).get('status') or {}).get('podIP')
        if (not pod or pod.get('metadata', {}).get('uid') != record.get('pod_uid')
                or not isinstance(address, str) or not address):
            raise ExecutionPodError('browser_unavailable', 'The Run has no browser')
        return {'address': address}

    def stop_browser(self, run_id):
        """Export the state if the browser still runs, then end it. `storage_state` is null when
        there was nothing to export (never started, already gone, or the export failed)."""
        import json
        try:
            link = json.loads(self._browser_runs_path(run_id).read_bytes())
        except FileNotFoundError:
            return {'storage_state': None}
        state = None
        try:
            state = self.browser_state(run_id)['storage_state']
        except ExecutionPodError:
            pass
        try:
            record = self._read_command(link['operation_id'])
            self.stop_background(link['operation_id'])
        except ExecutionPodError as error:
            # Only proof that the browser is already gone counts as stopped; any other failure
            # keeps the record so a later stop can try again.
            if error.code not in ('command_not_found', 'pod_interrupted'):
                raise
        else:
            try:
                self._browser_exec(record, 'cleanup', timeout=15)
            except Exception:
                pass
        self._browser_runs_path(run_id).unlink(missing_ok=True)
        return {'storage_state': state}

    def start_preview(self, request):
        operation = request['operation_id']
        if not isinstance(operation, str):
            raise ValueError('canonical operation UUID required')
        # A delayed handler must see its refusal even if retention expires
        # while it is still in preflight or waiting for command admission.
        with self.lock:
            self.preview_starts[operation] += 1
        try:
            return self._start_preview(request)
        finally:
            with self.lock:
                self.preview_starts[operation] -= 1
                if not self.preview_starts[operation]:
                    del self.preview_starts[operation]

    def _start_preview(self, request):
        import base64
        import ipaddress
        import time
        from control import scratch_resource_name
        operation, scratch, port = request['operation_id'], request['scratch_space_id'], request['port']
        if type(port) is not int or not 1 <= port <= 65535:
            raise ValueError('invalid preview port')
        refresh = getattr(self.backend, 'ensure_v2_network_policy', None)
        if refresh is not None:
            refresh()
        if port != self.config.get('preview_port'):
            raise ValueError('preview port not allowed')
        # Runs share the Pod and its one preview port: a port that already answers
        # belongs to another process, whose server must not be shown as this one.
        pod = self._get('pod', scratch_resource_name(scratch))
        uid = (pod or {}).get('metadata', {}).get('uid')
        if uid and any(self._port_answers(scratch, uid, port, host)
                       for host in ('127.0.0.1', (pod or {}).get('status', {}).get('podIP')) if host):
            raise ExecutionPodError('preview_start_failed',
                                    f'Port {port} is already serving in this Scratch Space; stop that process first')
        command = {key: request[key] for key in ('operation_id', 'scratch_space_id', 'run_id', 'code', 'proxy_credential')
                   if key in request}
        command.update(background=True, cwd=request.get('cwd') or '.')
        deadline = time.monotonic() + 60
        status = self.submit_command(command, kind='preview')
        self._check_background_start(status)
        original_uid = self._read_command(operation)['pod_uid']
        while time.monotonic() < deadline:
            record = self.command_result(operation)
            self._check_background_start(record)
            pod = self._get('pod', scratch_resource_name(scratch))
            if not pod or pod.get('status', {}).get('phase') != 'Running':
                break
            uid, address = pod.get('metadata', {}).get('uid'), pod.get('status', {}).get('podIP')
            if uid != original_uid:
                break
            if record.get('status') not in ('queued', 'running'):
                break
            if record.get('status') == 'running' and uid and address:
                # Probe the Pod address the preview gateway uses: a loopback-only
                # server is not ready for it.
                if self._port_answers(scratch, uid, port, address):
                    parsed = ipaddress.ip_address(address)
                    host = '[' + str(parsed) + ']' if parsed.version == 6 else str(parsed)
                    return {'operation_id': operation, 'address': f'{host}:{port}'}
            time.sleep(.5)
        tail = []
        for stream in ('stdout', 'stderr'):
            try:
                chunk = self.background_log({'operation_id': operation, 'stream': stream, 'limit': 4096})
                tail.append(base64.b64decode(chunk['data'], validate=True).decode('utf-8', errors='replace'))
            except Exception:
                pass
        stop_failed = False
        try:
            self.stop_background(operation)
        except Exception:
            stop_failed = True
        message = ''.join(tail)[-8192:]
        credential = request.get('proxy_credential')
        if isinstance(credential, str) and credential:
            message = message.replace(credential, '[redacted]')
        if stop_failed:
            message += '\nCould not stop the preview process.'
        raise ExecutionPodError('preview_start_failed', message or 'Preview did not accept connections within 60 seconds')

    def _port_answers(self, scratch, uid, port, host):
        import json
        from control import scratch_resource_name
        try:
            probe = self.backend.kube(['exec', scratch_resource_name(scratch), '-c', 'execution', '--'] +
                                      helper_command('port-check', uid, str(port), host), check=False, timeout=5)
            return probe.returncode == 0 and json.loads(probe.stdout).get('ready') is True
        except Exception:
            return False

    def clear_thread(self, request):
        from control import scratch_resource_name

        settings = request['settings']
        scratch = settings['scratch_space_id']
        name = scratch_resource_name(scratch)
        with self._space_lock(scratch):
            claim = self._get('pvc', self.config.get('claim_name', name))
            if claim is None:
                return {'cleared': True}
            if 'placement' not in settings:
                self.ensure(settings)
            return self.file_operation('clear_thread', {
                'scratch_space_id': scratch, 'thread_id': request['thread_id'],
            })

    def file_operation(self, operation, request):
        import json
        from control import scratch_resource_name
        if operation not in ('read', 'search', 'write', 'manifest', 'patch', 'clear_thread', 'usage'):
            raise ValueError('invalid file operation')
        scratch = request['scratch_space_id']
        name = scratch_resource_name(scratch)
        with self._space_lock(scratch):
            pod = self._get('pod', name)
            if not pod or pod.get('status', {}).get('phase') != 'Running':
                raise ExecutionPodError('pod_unavailable', 'Execution Pod is not running')
            uid = pod.get('metadata', {}).get('uid')
            if not self.admitted or not uid or self._admitted_uid_for(scratch, pod) != uid:
                raise ExecutionPodError('admission_unverified', 'Execution Pod has not passed admission')
            self._verify_helper(pod)
            # An Agent reading, searching, writing or patching files is working in the Pod
            # just as a command is, so the call keeps the Pod from being stopped as idle
            # (#1375). Usage, manifest and Thread cleanup calls come from the server and
            # must not keep an unused Pod alive.
            if operation in ('read', 'search', 'write', 'patch'):
                self.touch_space(scratch)
            result = self.backend.kube(['exec', '-i', name, '-c', 'execution', '--'] +
                                       helper_command('files', operation, uid),
                                       data=json.dumps(request, separators=(',', ':')).encode(), check=False, timeout=45)
            if result.returncode:
                # The Pod is running, so the helper may have changed files before the exec
                # failed: unlike `pod_unavailable`, this is no proof that nothing happened,
                # and callers must not repeat a patch or write on it.
                raise ExecutionPodError('file_helper_failed', 'File helper failed; the call may have taken effect')
            response = json.loads(result.stdout)
            if 'error' in response:
                raise ExecutionPodError(response['error']['code'], response['error']['message'])
            return response['result']

    def background_log(self, request):
        import json
        operation_id = request['operation_id']
        record = self._read_command(operation_id)
        if not record.get('background'):
            raise ExecutionPodError('not_background', 'Command is not a background process')
        stream, offset, limit = request['stream'], request.get('offset'), request['limit']
        if (stream not in ('stdout', 'stderr') or type(limit) is not int or not 1 <= limit <= 262144
                or (offset is not None and (type(offset) is not int or offset < 0))):
            raise ValueError('invalid log request')
        result = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
            helper_command('output', operation_id, stream, 'tail' if offset is None else str(offset), str(limit)),
            check=False, timeout=45)
        if result.returncode != 0:
            raise ExecutionPodError('log_unavailable', 'Background output unavailable')
        return json.loads(result.stdout)

    def stop_background(self, operation_id, *, reason='stopped'):
        record = self._read_command(operation_id)
        if not record.get('background'):
            raise ExecutionPodError('not_background', 'Command is not a background process')
        if (record['status'] == 'failed' or
                (record['status'] == 'interrupted' and not record.get('docker_enabled') and not record.get('time_limited'))):
            return self.command_result(operation_id)
        return self._stop_command(operation_id, reason=reason)

    def _stop_command(self, operation_id, *, reason='stopped'):
        import json
        import time
        record = self._read_command(operation_id)
        if record.get('pod_stop_confirmed') or record.get('run_stop_confirmed'):
            return self.command_result(operation_id, retry_stop=False)
        if background_end_pending(record):
            fields = {'requested_stop_reason': record.get('requested_stop_reason', reason)}
            if record['status'] == 'queued':
                fields['stop_reason'] = fields['requested_stop_reason']
            record = self._update_command(operation_id, status=record['status'], **fields)
        with self.lock:
            future = self.futures.get(operation_id)
        if record['status'] == 'queued' and future and future.cancel():
            return self.command_result(operation_id, retry_stop=False)
        if (record['status'] in ('completed', 'timed_out', 'stopped', 'cancelled', 'interrupted')
                and not (record['status'] == 'interrupted' and (record.get('docker_enabled') or record.get('time_limited')))):
            return self.command_result(operation_id, retry_stop=False)
        interrupted_docker = record['status'] == 'interrupted' and (record.get('docker_enabled') or record.get('time_limited'))
        pod = self._get('pod', record['pod'])
        if not pod or pod.get('metadata', {}).get('uid') != record['pod_uid']:
            if pod and record.get('background'):
                self._update_command(operation_id, status='interrupted', stop_reason='pod_lost',
                                     pod_stop_confirmed=True, stop_pending=False, terminal_at=time.time())
                return self.command_result(operation_id, retry_stop=False)
            if interrupted_docker:
                return self.command_result(operation_id, retry_stop=False)
            raise ExecutionPodError('pod_interrupted', 'The original Execution Pod is unavailable')
        def docker_running():
            observed = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                         helper_command('running', operation_id), check=False, timeout=5)
            if observed.returncode != 0:
                raise RuntimeError('Could not check Docker command state')
            running = json.loads(observed.stdout).get('running')
            if type(running) is not bool:
                raise ValueError('Invalid Docker command state')
            return running
        def docker_finished():
            # An interrupted Docker command whose supervisor has not published its marker yet is not
            # finished. Claiming the operation first fences that supervisor out, so it can never start
            # a command that was meant to stop.
            observed = self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] +
                                         helper_command('claim', operation_id, record['pod_uid']), check=False, timeout=5)
            if observed.returncode != 0:
                raise RuntimeError('Could not fence Docker command start')
            created = json.loads(observed.stdout).get('created')
            if type(created) is not bool:
                raise ValueError('Invalid Docker command claim')
            if created:
                return True, True
            # The stop fence precedes this read. An unpublished supervisor
            # must check it after publishing its identity and before spawning.
            return not docker_running(), bool(record.get('persistent_stop') or record.get('stop_signal_sent'))
        if record.get('time_limited') and record['status'] == 'interrupted':
            self.command_result(operation_id, retry_stop=False)
            if not background_end_pending(self._read_command(operation_id)):
                return self.command_result(operation_id, retry_stop=False, observe_late=False)
        absent, confirmed = docker_finished() if interrupted_docker else (False, False)
        if absent:
            current = self.command_result(operation_id, retry_stop=False)
            if current['status'] in ('completed', 'timed_out', 'stopped', 'cancelled'):
                return current
            if confirmed:
                self._update_command(operation_id, status='interrupted', run_stop_confirmed=True,
                                     stop_pending=False, stop_reason=record['requested_stop_reason'], terminal_at=time.time())
            return self.command_result(operation_id, retry_stop=False)
        # A future can leave the queue before its in-Pod supervisor publishes
        # the stop marker. Wait for that short startup window instead of losing
        # a stop request at the queued-to-running transition.
        deadline = time.monotonic() + 10
        while True:
            try:
                self.backend.kube(['exec', record['pod'], '-c', 'execution', '--'] + helper_command('stop', operation_id, record['pod_uid']))
                if interrupted_docker:
                    self._update_command(operation_id, status='interrupted', stop_signal_sent=True)
                return {'operation_id': operation_id, 'status': 'stopping'}
            except Exception as error:
                current = self.command_result(operation_id, retry_stop=False)
                if current['status'] in ('completed', 'timed_out', 'stopped', 'cancelled'):
                    return current
                if current['status'] == 'interrupted':
                    if not interrupted_docker:
                        return current
                    try:
                        if not docker_running():
                            return current
                    except Exception:
                        pass
                if time.monotonic() >= deadline:
                    raise ExecutionPodError('stop_failed', 'Could not stop background process: ' + str(error)) from error
                time.sleep(.1)

    def change_log(self, scratch_space_id, offset=0, limit=65536):
        import json
        from control import scratch_resource_name

        if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 262144:
            raise ValueError('invalid log offset or limit')
        name = scratch_resource_name(scratch_space_id)
        try:
            result = self.backend.kube(['exec', name, '-c', 'execution', '--'] + helper_command('changes', str(offset), str(limit)))
            return json.loads(result.stdout)
        except Exception as error:
            raise ExecutionPodError('change_log_unavailable', 'Could not read system changes: ' + str(error)) from error

    def touch_space(self, scratch_space_id, *, now=None):
        import time
        with self.lock:
            timestamp = time.time() if now is None else now
            state = self._read_space_state(scratch_space_id) or self._new_space_state(scratch_space_id, now=timestamp)
            timestamp = max(timestamp, state.get('last_command_at', timestamp))
            state['last_command_at'] = timestamp
            self._write_space_state(scratch_space_id, state)

    def viewer_heartbeat(self, scratch_space_id, viewer_id, *, now=None):
        import time
        from control import scratch_resource_name
        scratch_resource_name(scratch_space_id)
        if not isinstance(viewer_id, str) or not viewer_id:
            raise ValueError('viewer_id must be a nonempty string')
        with self.lock:
            expiry = (time.time() if now is None else now) + 60
            self.viewers.setdefault(scratch_space_id, {})[viewer_id] = expiry
            self.touch_space(scratch_space_id, now=expiry)
        return {'active': True}

    def _refresh_background_start(self, record, state):
        """Use the signed supervisor start to schedule the backup stop."""
        if not record.get('time_limited') or record.get('helper_started'):
            return
        operation = record['operation_id']
        marker = state.get('supervisor')
        if (state.get('running') is True and isinstance(marker, dict)
                and marker.get('operation_id') == operation and marker.get('pod_uid') == record['pod_uid']
                and isinstance(marker.get('running_at'), (int, float))
                and self._background_proof_valid(record, marker)):
            self._update_command(operation, status=record['status'], helper_started=True,
                                 running_at=marker['running_at'], helper_protocol=marker['protocol_version'])

    def _background_hold(self, scratch_id, current):
        """Keep the Pod available for active timed Background commands and their backup stop."""
        paths = self._space_journal_paths(scratch_id)
        with self.lock:
            candidates = [self.journal_metadata.get(path.name) for path in paths]
        for metadata in candidates:
            if metadata is None:
                continue
            _, _, _, _, end, pending, _, _ = metadata
            if end is not None and pending and current < end + BACKGROUND_STOP_GRACE_SECONDS + IDLE_MONITOR_SECONDS:
                return True
        return False

    def stop_idle(self, *, now=None):
        import json
        import time
        from control import scratch_resource_name
        current = time.time() if now is None else now
        self._ensure_journal_index()
        with self.lock:
            spaces_with_records = self.journal_index.keys() | self.session_index.keys()
        for scratch_id in spaces_with_records:
            try:
                self.prune_space(scratch_id, now=current)
            except Exception as error:
                log.warning('Execution Pod journal cleanup failed: ' + str(error))
        if self._in_memory_spaces:
            targets = [(None, state) for state in self._iter_space_states()]
        else:
            directory = self.backend.root / 'execution-v2-spaces'
            if not directory.exists():
                return
            targets = [(path, None) for path in directory.glob('*.json')]
        for path, state in targets:
            try:
                entry = json.loads(path.read_bytes()) if state is None else state
                scratch_id = entry['scratch_space_id']
                with self._space_lock(scratch_id):
                    with self.lock:
                        space = json.loads(path.read_bytes()) if path is not None else self._read_space_state(scratch_id)
                        if space is None:
                            continue
                        unconfirmed = space.get('termination_unconfirmed', False)
                        foreground = self.foreground_jobs.get(scratch_id, 0)
                    held = self._background_hold(scratch_id, current)
                    outdated = False
                    if not unconfirmed and scratch_id in self.helper_checks:
                        pod = self._get('pod', scratch_resource_name(scratch_id))
                        outdated = self._pod_update_due(scratch_id, pod, current, held=held)
                        if (not outdated and (not pod or
                                self._pod_base_image(pod) == self.config.get('helper_image'))):
                            self.helper_checks.discard(scratch_id)
                    forced_update = outdated and (
                        self.config.get('base_apply_immediately', False)
                        or current >= space.get('base_update_since', current) + 86400
                        or not protocol_supported(((pod or {}).get('metadata', {}).get('annotations', {})
                                                   .get('aidash.run/helper-protocol', LEGACY_HELPER_PROTOCOL))))
                    if not unconfirmed and foreground and not forced_update:
                        continue
                    if not unconfirmed and not outdated:
                        # Provisioning has its own scheduler and bootstrap deadlines.
                        if (isinstance(getattr(self.backend, 'binding', None), dict)
                                and not space.get('admitted_pod_uid')):
                            continue
                        if held:
                            continue
                        with self.lock:
                            if current - space['last_command_at'] < 300:
                                continue
                            viewers = self.viewers.get(scratch_id, {})
                            self.viewers[scratch_id] = {key: expiry for key, expiry in viewers.items() if expiry > current}
                            if self.viewers[scratch_id]:
                                continue
                    if outdated or unconfirmed or self._get('pod', scratch_resource_name(scratch_id)):
                        self.stop(scratch_id, reason='pod_updated' if outdated else 'pod_idle')
                        self.helper_checks.discard(scratch_id)
            except Exception as error:
                log.warning('Execution Pod idle cleanup failed: ' + str(error))

    def start_idle_monitor(self):
        import threading
        import time

        def monitor():
            while True:
                try:
                    self.stop_idle()
                except Exception as error:
                    log.warning('Execution Pod idle monitor failed: ' + str(error))
                time.sleep(IDLE_MONITOR_SECONDS)

        threading.Thread(target=monitor, name='execution-pod-idle', daemon=True).start()

    def _python_session_path(self, scratch_space_id, run_id):
        import hashlib
        import json
        from control import scratch_resource_name
        scratch_resource_name(scratch_space_id)
        if not isinstance(run_id, str) or not run_id or len(run_id) > 256:
            raise ValueError('run_id must be a nonempty string of at most 256 characters')
        key = hashlib.sha256(json.dumps([scratch_space_id, run_id], ensure_ascii=False).encode()).hexdigest()
        directory = self.backend.root / 'execution-v2-python'
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        return directory / (key + '.json')

    def _session_stop_path(self, scratch_space_id, run_id):
        return self._python_session_path(scratch_space_id, run_id).with_suffix('.stopped')

    def _check_run_open(self, scratch_space_id, run_id, kind):
        import json
        path = self._session_stop_path(scratch_space_id, run_id)
        if path.exists() and (kind in RUN_SESSION_KINDS or json.loads(path.read_bytes()).get('all_commands')):
            raise ExecutionPodError('command_refused', "This Run's processes have ended")

    def _check_sessions_open(self, scratch_space_id, run_id):
        if self._session_stop_path(scratch_space_id, run_id).exists():
            raise ExecutionPodError('command_refused', "This Run's sessions have ended")

    def stop_sessions(self, scratch_space_id, run_id):
        return self.stop_run(scratch_space_id, run_id, RUN_SESSION_KINDS, seal_sessions=True)

    def start_python(self, scratch_space_id, run_id, proxy_credential=None):
        with self._space_lock(scratch_space_id):
            return self._start_python(scratch_space_id, run_id, proxy_credential)

    def _start_python(self, scratch_space_id, run_id, proxy_credential=None, *, expected_session_id=None):
        import json
        import shlex
        import uuid
        from control import save, scratch_resource_name

        if not self.admitted:
            raise ExecutionPodError('admission_unverified', 'Execution Pod admission has not been verified')
        self._check_sessions_open(scratch_space_id, run_id)
        path = self._python_session_path(scratch_space_id, run_id)
        prior = json.loads(path.read_bytes()) if path.exists() else None
        reset_message = 'The expected Python session ended or was replaced. Rebuild its state before retrying.'
        if expected_session_id is not None and (not prior or prior['operation_id'] != expected_session_id):
            raise ExecutionPodError('session_reset', reset_message)
        if prior:
            record = self._read_command(prior['operation_id'])
            pod = self._get('pod', scratch_resource_name(scratch_space_id))
            same_pod = bool(pod and pod.get('metadata', {}).get('uid') == record.get('pod_uid'))
            if record['status'] == 'interrupted' and same_pod:
                observed = self.command_result(prior['operation_id'], retry_stop=False)
                if observed['status'] == 'interrupted':
                    raise ExecutionPodError('session_interrupted',
                                            'The previous Python session outcome is unknown; it cannot be restarted yet')
                record = self._read_command(prior['operation_id'])
            if record['status'] in ('queued', 'running') and same_pod:
                stopping = record.get('interpreter_stopping')
                # The Pod can record an interpreter exit before the Runner's journal catches up.
                check_outcome = stopping or (expected_session_id is not None and record['status'] == 'running')
                outcome = self._interpreter_outcome(prior['operation_id']) if check_outcome else None
                if outcome not in ('completed', 'timed_out', 'stopped'):
                    if stopping:
                        raise ExecutionPodError('session_interrupted',
                                                'The previous Python session is being stopped; it cannot be restarted yet')
                    return prior
            replaced = not same_pod and record['status'] in ('running', 'queued', 'interrupted')
        else:
            replaced = False
        if expected_session_id is not None:
            raise ExecutionPodError('session_reset', reset_message)
        self._check_python(scratch_space_id)
        operation_id = str(uuid.uuid4())
        socket_path = '/run/aidash/' + operation_id + '.sock'
        code = 'exec ' + shlex.join(guest_helper_command('python_session', 'serve', socket_path, guest_python=True))
        self.submit_command({'operation_id': operation_id, 'scratch_space_id': scratch_space_id,
                             'run_id': run_id, 'code': code, 'background': True,
                             'proxy_credential': proxy_credential}, kind='python_session')
        session = {'operation_id': operation_id, 'scratch_space_id': scratch_space_id,
                   'run_id': run_id, 'socket_path': socket_path}
        self._ensure_journal_index()
        if replaced:
            session['session_replaced'] = True
        save(path, session)
        with self.lock:
            self.session_index.setdefault(scratch_space_id, set()).add(path.name)
        return session

    def _check_python(self, scratch_space_id):
        import json
        from control import scratch_resource_name
        pod = self._get('pod', scratch_resource_name(scratch_space_id))
        if not pod or pod.get('status', {}).get('phase') != 'Running':
            raise ExecutionPodError('pod_unavailable', 'Execution Pod is not running')
        uid = pod.get('metadata', {}).get('uid')
        containers = pod.get('spec', {}).get('containers', [])
        execution = next((item for item in containers if item.get('name') == 'execution'), {})
        caps = execution.get('securityContext', {}).get('capabilities', {}).get('add', [])
        mode = 'docker' if 'NET_ADMIN' in caps else 'normal'
        probe = self.backend.kube(['exec', scratch_resource_name(scratch_space_id), '-c', 'execution', '--'] +
                                  helper_command('python-check', mode, uid), check=False, timeout=20)
        if probe.returncode != 0:
            raise ExecutionPodError('pod_unavailable', 'Could not check the image Python interpreter')
        if json.loads(probe.stdout).get('available') is not True:
            raise ExecutionPodError('python_unavailable', 'This image has no python3. Install it with apt (for example `apt-get install -y python3`) and try again.')

    def python_cell(self, request):
        with self._space_lock(request['scratch_space_id']):
            return self._python_cell(request)

    def _python_cell(self, request):
        import base64
        import shlex

        env = request.get('env', {})
        if not isinstance(env, dict) or any(not isinstance(k, str) or not isinstance(v, str) or '\x00' in k or '\x00' in v for k, v in env.items()):
            raise ValueError('environment must contain strings without NUL')
        if env:
            raise ValueError('custom environment is not supported')

        operation_id = request['operation_id']
        path = self._command_path(operation_id)
        original_digest = request_identity(request)
        with self.lock:
            if path.exists():
                prior = self._read_command(operation_id)
                if prior.get('client_digest') != original_digest:
                    log_command_conflict(operation_id, 'python_cell', prior.get('client_fields'), request)
                    raise ExecutionPodError('command_conflict', 'Operation ID was already used for another command')
                return self.command_result(operation_id, observe_late=False)
        code = request['code']
        if not isinstance(code, str) or '\x00' in code or len(code.encode('utf-8')) > 65536:
            raise ValueError('Python code exceeds the limit')
        if any(not isinstance(request.get(key, '.'), str) or '\x00' in request.get(key, '.') for key in ('cwd', 'run_id')):
            raise ValueError('Python request contains NUL')
        validate_cwd(request.get('cwd', '.'))
        seconds = execution_timeout(request)
        session = self._start_python(request['scratch_space_id'], request['run_id'], request.get('proxy_credential'),
                                     expected_session_id=request.get('expected_session_id'))
        output_limit = self.config.get('output_bytes', getattr(self.backend, 'config', {}).get('output_bytes', 8388608))
        cell_limit = max(1, min(8388608, (output_limit - 4096) // 6))
        encoded = base64.b64encode(code.encode('utf-8')).decode('ascii')
        cwd_encoded = base64.b64encode(request.get('cwd', '.').encode('utf-8')).decode('ascii')
        from control import scratch_resource_name
        pod = self._get('pod', scratch_resource_name(request['scratch_space_id']))
        command = shlex.join(guest_helper_command(
            'python_session', 'cell', session['socket_path'], str(seconds), str(cell_limit),
            encoded, cwd_encoded, static=rust_pod(pod or {})))
        result = self.submit_command({'operation_id': operation_id, 'scratch_space_id': request['scratch_space_id'],
                                    'run_id': request['run_id'], 'code': command,
                                    'cwd': request.get('cwd', '.'), 'timeout_seconds': seconds},
                                   kind='python_cell', session_operation_id=session['operation_id'],
                                   client_digest=original_digest, session_replaced=session.get('session_replaced', False),
                                   client_fields=request_fields(request))
        if session.pop('session_replaced', False):
            from control import save
            save(self._python_session_path(request['scratch_space_id'], request['run_id']), session)
        return result

    def stop_python(self, scratch_space_id, run_id):
        return self.stop_run(scratch_space_id, run_id, {'python_session'})


def execution_timeout(request):
    """Validate the public command deadline in seconds."""
    timeout = request.get('timeout_seconds', 600)
    if type(timeout) is not int or not 1 <= timeout <= 86400:
        raise ValueError('timeout_seconds must be an integer between 1 and 86400')
    return timeout


class BoundedOutput:
    """Drain both streams while retaining at most the configured total bytes."""

    def __init__(self, limit, *, capture_tail=False):
        if type(limit) is not int or limit < 0:
            raise ValueError('output limit must be a nonnegative integer')
        self.limit = limit
        self.tail = bytearray() if capture_tail else None
        self.streams = {'stdout': bytearray(), 'stderr': bytearray()}
        self.truncated = False
        self.used = 0

    def add(self, stream, data):
        if self.tail is not None:
            self.tail.extend(data[-4096:])
            del self.tail[:-4096]
        room = self.limit - self.used
        chunk = data[:room]
        self.streams[stream].extend(chunk)
        self.used += len(chunk)
        self.truncated |= len(chunk) < len(data)

    def public(self):
        import base64
        result = {**{name: base64.b64encode(value).decode('ascii') for name, value in self.streams.items()},
                'truncated': self.truncated}
        if self.tail is not None:
            result['output_tail'] = base64.b64encode(self.tail).decode('ascii')
        return result


class _ResultFrameReader:
    def __init__(self, token, output):
        self.prefix = b'\x1eaidash-result:' + token.encode('ascii') + b':'
        self.output = output
        self.pending = b''
        self.result = None

    def add(self, chunk, *, final=False):
        import json
        self.pending += chunk
        while self.pending:
            position = self.pending.find(self.prefix)
            if position < 0:
                count = len(self.pending) if final else max(0, len(self.pending) - len(self.prefix) + 1)
                self.output.add('stderr', self.pending[:count])
                self.pending = self.pending[count:]
                return
            if position:
                self.output.add('stderr', self.pending[:position])
                self.pending = self.pending[position:]
            end = self.pending.find(b'\n', len(self.prefix))
            if end < 0 and len(self.pending) < 8192 and not final:
                return
            if end >= 0 and end < 8192:
                try:
                    parsed = json.loads(self.pending[len(self.prefix):end])
                except (ValueError, UnicodeDecodeError):
                    parsed = None
                if isinstance(parsed, dict) and self.result is None:
                    self.result = parsed
                    self.pending = self.pending[end + 1:]
                    continue
            self.output.add('stderr', self.pending[:1])
            self.pending = self.pending[1:]


def drain_process(argv, environment, output_limit, timeout, on_output=None, *, frame_token=None, input_data=None, input_prefix=b'', capture_tail=False):
    """Drain a trusted transport without buffering unbounded command output."""
    import os
    import selectors
    import signal
    import subprocess
    import time

    output = BoundedOutput(output_limit, capture_tail=capture_tail)
    frame = _ResultFrameReader(frame_token, output) if frame_token else None
    payload = input_prefix + ((frame_token + '\n').encode('ascii') if frame else b'') + (input_data or b'')
    process = subprocess.Popen(argv, stdin=subprocess.PIPE if payload else subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                               env=environment, start_new_session=True)
    expires = None if timeout is None else time.monotonic() + timeout
    timed_out = False
    last_publish = 0.0
    with selectors.DefaultSelector() as selector:
        selector.register(process.stdout, selectors.EVENT_READ, 'stdout')
        selector.register(process.stderr, selectors.EVENT_READ, 'stderr')
        pending_input = memoryview(payload)
        if process.stdin:
            os.set_blocking(process.stdin.fileno(), False)
            selector.register(process.stdin, selectors.EVENT_WRITE, 'stdin')
        try:
            while selector.get_map() or process.poll() is None:
                if expires is not None and time.monotonic() >= expires and not timed_out:
                    timed_out = True
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    break
                for key, _ in selector.select(.1):
                    if key.data == 'stdin':
                        try:
                            count = os.write(key.fd, pending_input[:65536])
                            pending_input = pending_input[count:]
                        except BlockingIOError:
                            continue
                        except BrokenPipeError:
                            pending_input = memoryview(b'')
                        if not pending_input:
                            selector.unregister(key.fileobj)
                            key.fileobj.close()
                        continue
                    chunk = os.read(key.fileobj.fileno(), 65536)
                    if chunk:
                        if frame and key.data == 'stderr':
                            frame.add(chunk)
                        else:
                            output.add(key.data, chunk)
                        if on_output and time.monotonic() - last_publish >= .5:
                            on_output(output.public())
                            last_publish = time.monotonic()
                    else:
                        selector.unregister(key.fileobj)
                        key.fileobj.close()
            exit_code = process.wait()
        finally:
            if process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
            for key in list(selector.get_map().values()):
                key.fileobj.close()
    if frame:
        frame.add(b'', final=True)
    return {'exit_code': exit_code, 'transport_timed_out': timed_out, 'output': output.public(),
            'framed_result': frame.result if frame else None}


def verified_guest_limit(evidence):
    if isinstance(evidence, dict):
        host, guest = evidence.get('host_tasks'), evidence.get('guest_processes')
        if (type(host) is int and type(guest) is int and guest > 0
                and guest == (host - 64) // 3 and evidence.get('swap_bytes') == 0):
            return guest
    raise ExecutionPodError('admission_unverified', 'Node guard did not verify the Sentry task limits')


def verify_user_probe(report, *, docker, processes, check_forks=True):
    """Fail closed unless a real user child has the expected isolation profile."""
    if report.get('uid') != 0 or 'gvisor' not in str(report.get('kernel', '')).lower():
        raise ValueError('gVisor root user required')
    if report.get('no_new_privs') != 1:
        raise ValueError('user process restrictions do not match the profile')
    if not docker and (report.get('process_limit') != [processes, processes]
                       or report.get('process_limit_locked') is not True
                       or report.get('process_limit_unraiseable') is not True
                       or (check_forks and report.get('fork_denied') is not True)):
        raise ValueError('user process ceiling is not enforced')
    if any(report.get(key) is not True for key in ('system_absent', 'user_namespace_blocked', 'proc_root_blocked')):
        raise ValueError('chroot isolation evidence is incomplete')
    if report.get('service_account_absent') is not True:
        raise ValueError('service account token is exposed')
    if (report.get('root_writable') is not True and report.get('root_full') is not True) or report.get('helpers_read_only') is not True:
        raise ValueError('system root or helper mount protection is invalid')
    caps = report.get('caps', {})
    names = ('CapInh', 'CapPrm', 'CapEff', 'CapBnd', 'CapAmb')
    if any(type(caps.get(name)) is not int for name in names):
        raise ValueError('capability evidence is incomplete')
    if any(caps[name] & ((1 << 6) | (1 << 7) | (1 << 19) | (1 << 24)) for name in names):
        raise ValueError('unsafe process-control capabilities remain available')
    blocked = (1 << 12) | (1 << 13) | (1 << 21)
    if docker:
        if any(caps[name] & blocked != blocked for name in ('CapPrm', 'CapEff', 'CapBnd')):
            raise ValueError('Docker capabilities are unavailable')
        if report.get('raw_socket') is not True:
            raise ValueError('Docker raw sockets are unavailable')
    elif any(caps[name] & (blocked | (1 << 18)) for name in names) or report.get('raw_socket') is not False:
        raise ValueError('Docker capabilities remain available to the user process')


def verify_network_probe(report, *, docker, spoof_seen):
    """Check positive gateway and negative network/spoof controls."""
    if report.get('gateway') is not True:
        raise ValueError('egress gateway is unreachable')
    if any(report.get(name) is not False for name in ('peer', 'node', 'metadata', 'internet')):
        raise ValueError('network isolation probe failed')
    if docker and (report.get('raw_sent') is not True or spoof_seen is not False):
        raise ValueError('spoofed packet isolation is unverified')


def preview_ingress_from_legacy(policies):
    """Read the gateway identity and port from the deployed v1 Preview policy."""
    candidates = [policy for policy in policies if policy.get('metadata', {}).get('name', '').endswith('-preview-sandbox')]
    if not candidates:
        return None
    if len(candidates) != 1:
        raise ValueError('multiple Preview gateway policies')
    policy = candidates[0]
    release = policy['metadata']['name'][:-len('-preview-sandbox')]
    spec = policy.get('spec', {})
    selector = spec.get('podSelector', {})
    expressions = selector.get('matchExpressions', [])
    if (not release or spec.get('policyTypes') != ['Ingress'] or spec.get('egress') or
            selector.get('matchLabels') != {'aidash-sandbox': 'true'} or
            len(expressions) != 2 or
            {(item.get('key'), item.get('operator')) for item in expressions} !=
            {('aidash-v2', 'DoesNotExist'), ('aidash-journal', 'DoesNotExist')} or
            any(set(item) != {'key', 'operator'} for item in expressions)):
        raise ValueError('invalid Preview gateway policy selector')
    rules = spec.get('ingress')
    if not isinstance(rules, list) or len(rules) != 1:
        raise ValueError('invalid Preview gateway ingress')
    rule = rules[0]
    peers, ports = rule.get('from'), rule.get('ports')
    if (set(rule) != {'from', 'ports'} or not isinstance(peers, list) or len(peers) != 1
            or not isinstance(ports, list) or len(ports) not in (1, 2)):
        raise ValueError('invalid Preview gateway ingress')
    peer, port = peers[0], ports[0]
    # The optional second port is the Agent Browser's handover screen (ADR 0163).
    handover = ports[1] if len(ports) == 2 else None
    for extra in (handover,) if handover is not None else ():
        if (set(extra) - {'protocol', 'port'} or extra.get('protocol', 'TCP') != 'TCP'
                or type(extra.get('port')) is not int or not 1 <= extra['port'] <= 65535 or extra['port'] == port.get('port')):
            raise ValueError('invalid Preview gateway handover port')
    namespace = peer.get('namespaceSelector', {}).get('matchLabels', {})
    selector = peer.get('podSelector', {}).get('matchLabels', {})
    if (set(peer) != {'namespaceSelector', 'podSelector'} or
            set(peer['namespaceSelector']) != {'matchLabels'} or set(peer['podSelector']) != {'matchLabels'} or
            set(namespace) != {'kubernetes.io/metadata.name'} or not isinstance(namespace['kubernetes.io/metadata.name'], str) or
            not namespace['kubernetes.io/metadata.name'] or
            set(selector) != {'app.kubernetes.io/instance', 'app.kubernetes.io/component'} or
            selector['app.kubernetes.io/instance'] != release or selector['app.kubernetes.io/component'] not in ('server', 'preview') or
            set(port) - {'protocol', 'port'} or port.get('protocol', 'TCP') != 'TCP' or
            type(port.get('port')) is not int or not 1 <= port['port'] <= 65535):
        raise ValueError('invalid Preview gateway identity or port')
    found = {'preview_namespace': namespace['kubernetes.io/metadata.name'],
             'preview_selector': selector, 'preview_port': port['port']}
    if handover is not None:
        found['handover_port'] = handover['port']
    return found


def v2_preview_ingress(config):
    port, namespace, selector = (config.get(key) for key in ('preview_port', 'preview_namespace', 'preview_selector'))
    if port is None and namespace is None and selector is None:
        return []
    if (type(port) is not int or not 1 <= port <= 65535 or not isinstance(namespace, str) or not namespace or
            not isinstance(selector, dict) or set(selector) != {'app.kubernetes.io/instance', 'app.kubernetes.io/component'} or
            not isinstance(selector['app.kubernetes.io/instance'], str) or not selector['app.kubernetes.io/instance'] or
            selector['app.kubernetes.io/component'] not in ('server', 'preview')):
        raise ValueError('invalid Preview gateway configuration')
    ports = [port]
    handover = config.get('handover_port')
    if handover is not None:
        if type(handover) is not int or not 1 <= handover <= 65535:
            raise ValueError('invalid handover port')
        if handover != port:
            ports.append(handover)
    return [{'from': [{'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': namespace}},
                      'podSelector': {'matchLabels': selector}}],
             'ports': [{'protocol': 'TCP', 'port': value} for value in ports]}]


def v2_network_policy(config):
    """Restrict v2 Pods to the configured, internal Egress gateway."""
    import ipaddress
    from urllib.parse import urlsplit
    endpoint = urlsplit(config['proxy_endpoint'])
    try:
        address = ipaddress.ip_address(endpoint.hostname)
        port = endpoint.port
    except (TypeError, ValueError):
        raise ValueError('Egress gateway must be an IP origin with a valid port') from None
    if (endpoint.scheme not in ('http', 'https') or not port or endpoint.username or endpoint.password
            or endpoint.path not in ('', '/') or endpoint.query or endpoint.fragment
            or not address.is_private or address.is_link_local or address.is_loopback
            or address.is_multicast or address.is_unspecified):
        raise ValueError('Egress gateway must be a private non-link-local IP origin')
    namespace, selector = config.get('proxy_namespace'), config.get('proxy_selector')
    if not isinstance(namespace, str) or not namespace or not isinstance(selector, dict) or not selector:
        raise ValueError('Egress gateway namespace and Pod selector are required')
    if any(not isinstance(key, str) or not isinstance(value, str) for key, value in selector.items()):
        raise ValueError('invalid Egress gateway Pod selector')
    return {'apiVersion': 'networking.k8s.io/v1', 'kind': 'NetworkPolicy',
            'metadata': {'name': 'aidash-v2-egress', 'namespace': config['namespace']},
            'spec': {'podSelector': {'matchLabels': {'aidash-sandbox': 'true', 'aidash-v2': 'true'}},
                     'policyTypes': ['Ingress', 'Egress'], 'ingress': v2_preview_ingress(config),
                     'egress': [{'to': [{'namespaceSelector': {'matchLabels': {
                         'kubernetes.io/metadata.name': namespace}}, 'podSelector': {'matchLabels': selector}}],
                         'ports': [{'protocol': 'TCP', 'port': port}]}]}}


def network_canary_manifests(config, node, nonce):
    """Create a disposable listener with permissive ingress as a negative control."""
    from pathlib import Path
    import re
    if not isinstance(nonce, str) or not re.fullmatch('[0-9a-f]{32}', nonce):
        raise ValueError('invalid network canary nonce')
    if not isinstance(node, str) or not node:
        raise ValueError('network canary requires a node')
    name = 'admission-' + nonce
    labels = {'aidash-canary': nonce}
    metadata = {'name': name, 'namespace': config['namespace'],
                'labels': dict(labels, **{'aidash.run/v2-canary': 'true'})}
    security = {'runAsUser': 10000, 'runAsNonRoot': True, 'allowPrivilegeEscalation': False,
                'readOnlyRootFilesystem': True, 'capabilities': {'drop': ['ALL']},
                'seccompProfile': {'type': 'RuntimeDefault'}}
    pod = {'apiVersion': 'v1', 'kind': 'Pod', 'metadata': metadata,
           'spec': {'nodeName': node, 'restartPolicy': 'Never', 'automountServiceAccountToken': False,
                    'enableServiceLinks': False, 'hostNetwork': False, 'hostPID': False, 'hostIPC': False,
                    'terminationGracePeriodSeconds': 1,
                    'containers': [{'name': 'canary', 'image': config['helper_image'],
                                    'command': [IMAGE_BINARY, 'network-canary', 'serve', '18080', '18081', nonce]
                                    if release(config)[0] == 'rust' else ['python3', '-I', '-c', Path(__file__).with_name('network_canary.py').read_text(encoding='utf-8'),
                                                '18080', '18081', nonce],
                                    'securityContext': security,
                                    'readinessProbe': {'httpGet': {'path': '/ready', 'port': 18080},
                                                       'periodSeconds': 1, 'timeoutSeconds': 1},
                                    'resources': {'limits': {'cpu': '250m', 'memory': '128Mi'}}}]}}
    policy = {'apiVersion': 'networking.k8s.io/v1', 'kind': 'NetworkPolicy',
              'metadata': {'name': name, 'namespace': config['namespace'],
                           'labels': {'aidash.run/v2-canary': 'true'}},
              'spec': {'podSelector': {'matchLabels': labels}, 'policyTypes': ['Ingress', 'Egress'],
                       'ingress': [{'ports': [{'protocol': 'TCP', 'port': 18080},
                                              {'protocol': 'UDP', 'port': 18081}]}], 'egress': [{}]}}
    return policy, pod


def verify_positive_controls(report, *, metadata_server_absent=False):
    """Refuse negative evidence unless each target was independently reachable."""
    if type(metadata_server_absent) is not bool:
        raise ValueError('metadata_server_absent must be a boolean')
    missing = [name for name in ('peer', 'node', 'metadata', 'internet', 'gateway')
               if not (name == 'metadata' and metadata_server_absent) and report.get(name) is not True]
    if missing:
        raise ValueError('network positive control unavailable: ' + ', '.join(missing))


def _selector_matches(selector, labels):
    for key, value in selector.get('matchLabels', {}).items():
        if labels.get(key) != value:
            return False
    for expression in selector.get('matchExpressions', []):
        key, operator = expression['key'], expression['operator']
        values = expression.get('values', [])
        if operator == 'In' and (key not in labels or labels[key] not in values):
            return False
        if operator == 'NotIn' and key in labels and labels[key] in values:
            return False
        if operator == 'Exists' and key not in labels:
            return False
        if operator == 'DoesNotExist' and key in labels:
            return False
        if operator not in ('In', 'NotIn', 'Exists', 'DoesNotExist'):
            raise ValueError('unknown network policy selector operator')
    return True


def verify_network_policies(policies, labels, expected):
    """Reject additive policies that widen v2 ingress or Egress gateway access."""
    allowed = expected['spec']['egress'][0]
    allowed_peer = allowed['to'][0]
    allowed_port = allowed['ports'][0]['port']
    allowed_ingress = expected['spec'].get('ingress', [])
    found = False
    found_ingress = []
    for policy in policies:
        spec = policy['spec']
        if not _selector_matches(spec.get('podSelector', {}), labels):
            continue
        types = spec.get('policyTypes')
        ingress = types is None or 'Ingress' in types
        egress = ('Egress' in types) if types is not None else 'egress' in spec
        if ingress and any(rule not in allowed_ingress for rule in spec.get('ingress', [])):
            raise ValueError('network policy admits unexpected ingress')
        if ingress:
            found_ingress.extend(spec.get('ingress', []))
        if not egress:
            continue
        for rule in spec.get('egress', []):
            peers, ports = rule.get('to'), rule.get('ports')
            if not peers or not ports or any(peer != allowed_peer for peer in peers):
                raise ValueError('network policy admits an unexpected destination')
            for port in ports:
                if port.get('protocol', 'TCP') != 'TCP' or port.get('port') != allowed_port or 'endPort' in port:
                    raise ValueError('network policy admits an unexpected port')
            found = True
    if not found:
        raise ValueError('network policy does not admit the Egress gateway')
    if any(rule not in found_ingress for rule in allowed_ingress):
        raise ValueError('network policy does not admit Preview gateway ingress')
