"""Stream a Task Layer's upper directory to the server at Stint end; the Runner keeps no copy."""

from contextlib import contextmanager
import base64
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from uuid import UUID, uuid5


def _version(info):
    return info.st_dev, info.st_ino, info.st_ctime_ns, info.st_size


def _uninitialized(parent, upper):
    # Pod startup can create empty mount points before it creates upper.
    before = _version(os.fstat(parent))
    entries = set(os.listdir(parent))
    if upper in entries:
        return False
    observed = {}
    if '.space-reserve' in entries:
        reserve = os.stat('.space-reserve', dir_fd=parent, follow_symlinks=False)
        if not stat.S_ISREG(reserve.st_mode):
            return False
        observed['.space-reserve'] = _version(reserve)
        entries.remove('.space-reserve')
    if not entries <= {'lost+found', 'operation-output', 'operations', 'image-root', 'scratch'}:
        return False
    for name in entries:
        child = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
        try:
            observed[name] = _version(os.fstat(child))
            if os.listdir(child):
                return False
        finally:
            os.close(child)
    for name, expected in observed.items():
        if _version(os.stat(name, dir_fd=parent, follow_symlinks=False)) != expected:
            return False
    return _version(os.fstat(parent)) == before


def archive(root, output, *, allow_uninitialized=False):
    """PAX keeps file metadata and xattrs; overlay whiteouts are device entries."""
    links = {}
    observed = {}

    def header(path, info):
        item = tarfile.TarInfo(path)
        item.mode = stat.S_IMODE(info.st_mode)
        item.uid, item.gid = info.st_uid, info.st_gid
        item.mtime = info.st_mtime
        item.pax_headers['AIDASH.ctime_ns'] = str(info.st_ctime_ns)
        return item

    def attributes(item, fd):
        for name in os.listxattr(fd):
            value = os.getxattr(fd, name)
            item.pax_headers['AIDASH.xattr.' + name] = base64.b64encode(value).decode('ascii')

    # Pin each ancestor with a directory fd. Concurrent guest renames must
    # never redirect a privileged snapshot read through a different parent.
    def visit(tar, parent, name, path):
        info = os.stat(name, dir_fd=parent, follow_symlinks=False)
        observed[path] = _version(info)
        item = header(path, info)
        if stat.S_ISREG(info.st_mode):
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            with os.fdopen(os.open(name, flags, dir_fd=parent), 'rb') as source:
                if _version(os.fstat(source.fileno())) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
                key = info.st_dev, info.st_ino
                first = links.get(key)
                if first is not None:
                    item.type = tarfile.LNKTYPE
                    item.linkname, offset, prior = first
                    if prior != _version(info):
                        raise ValueError('Task Layer hard link changed during snapshot')
                    item.pax_headers.update({'AIDASH.file_offset': str(offset),
                                             'AIDASH.file_size': str(info.st_size)})
                    tar.addfile(item)
                else:
                    item.size = info.st_size
                    attributes(item, source.fileno())
                    tar.addfile(item, source)
                    if info.st_nlink > 1:
                        offset = tar.offset - ((item.size + 511) // 512) * 512
                        links[key] = path, offset, _version(info)
                if _version(os.fstat(source.fileno())) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
        elif stat.S_ISDIR(info.st_mode):
            fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            try:
                if _version(os.fstat(fd)) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
                item.type = tarfile.DIRTYPE
                attributes(item, fd)
                tar.addfile(item)
                for child in sorted(os.listdir(fd)):
                    visit(tar, fd, child, path + '/' + child)
                if _version(os.fstat(fd)) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
            finally:
                os.close(fd)
        else:
            if stat.S_ISLNK(info.st_mode):
                item.type = tarfile.SYMTYPE
                item.linkname = os.readlink(name, dir_fd=parent)
            elif stat.S_ISCHR(info.st_mode) or stat.S_ISBLK(info.st_mode):
                item.type = tarfile.CHRTYPE if stat.S_ISCHR(info.st_mode) else tarfile.BLKTYPE
                item.devmajor, item.devminor = os.major(info.st_rdev), os.minor(info.st_rdev)
            elif stat.S_ISFIFO(info.st_mode):
                item.type = tarfile.FIFOTYPE
            else:
                return
            tar.addfile(item)
        if _version(os.stat(name, dir_fd=parent, follow_symlinks=False)) != _version(info):
            raise ValueError('Task Layer changed during snapshot')

    def verify(parent, name, path):
        info = os.stat(name, dir_fd=parent, follow_symlinks=False)
        if observed.get(path) != _version(info):
            raise ValueError('Task Layer changed during snapshot')
        if stat.S_ISDIR(info.st_mode):
            child = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            try:
                if _version(os.fstat(child)) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
                for entry in os.listdir(child):
                    verify(child, entry, path + '/' + entry)
                if _version(os.fstat(child)) != _version(info):
                    raise ValueError('Task Layer changed during snapshot')
            finally:
                os.close(child)

    root = Path(root)
    parent = os.open(root.parent, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        if allow_uninitialized and _uninitialized(parent, root.name):
            with tarfile.open(fileobj=output, mode='w|', format=tarfile.PAX_FORMAT):
                pass
            return
        with tarfile.open(fileobj=output, mode='w|', format=tarfile.PAX_FORMAT) as tar:
            visit(tar, parent, root.name, '.')
        # Every recorded inode version must span the instant between the two walks.
        verify(parent, root.name, '.')
    finally:
        os.close(parent)


def _claim_labels_match(claim, binding):
    labels = (claim.get('metadata') or {}).get('labels') or {}
    if 'aidash.run/task-layer' in labels and labels['aidash.run/task-layer'] != binding['layer_id']:
        return False
    if 'aidash.run/scratch-space' in labels and labels['aidash.run/scratch-space'] != binding['scratch_space_id']:
        return False
    return True


def verify_claim(controller, claim, *, pv=None):
    """Check a Task Layer claim against the placement and its bound volume.

    Nothing is recorded: the claim and volume UIDs in Kubernetes are the
    identity, and the server names the claim it expects (#1731).
    """
    from execution_pod import ExecutionPodError

    binding = getattr(controller.backend, 'binding', None)
    if not isinstance(binding, dict):
        # Only a Task Layer claim has a placement to compare.
        return None
    meta = claim.get('metadata') or {}
    status = claim.get('status') or {}
    claim_uid = meta.get('uid')
    volume_name = (claim.get('spec') or {}).get('volumeName')
    if not _claim_labels_match(claim, binding):
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim labels do not match placement')
    if (not isinstance(claim_uid, str) or not claim_uid or status.get('phase') == 'Lost'
            or not isinstance(volume_name, str) or not volume_name):
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim identity is incomplete')
    if pv is None:
        pv = controller._get('pv', volume_name)
    if pv is not None and ((pv.get('spec') or {}).get('claimRef') or {}).get('uid') != claim_uid:
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer backing volume does not match claim')
    return {'claim_uid': claim_uid, 'volume_name': volume_name,
            'volume_uid': ((pv or {}).get('metadata') or {}).get('uid')}


def _pod_uses_layer(pod, claim_name, layer_id, expected_names):
    meta = pod.get('metadata') or {}
    labels = meta.get('labels') or {}
    if meta.get('name') in expected_names:
        return True
    if labels.get('aidash.run/task-layer') == layer_id or labels.get('aidash.run/layer-pruner') == layer_id:
        return True
    for volume in (pod.get('spec') or {}).get('volumes') or []:
        if isinstance(volume, dict) and (volume.get('persistentVolumeClaim') or {}).get('claimName') == claim_name:
            return True
    return False


# A reader exec must start this soon after the Runner checked the claim's
# Task generation; the reader refuses a later start.
READER_START_SECONDS = 60


@contextmanager
def archive_command(controller, name, stint, action="read-layer"):
    from execution_pod import ExecutionPodError, base_command

    backend = controller.backend
    writable = action == 'prune-layer'
    if writable:
        # A lost generation may still have a differently named Pod on the same PVC.
        owners = backend.kube_json(['get', 'pods', '-l',
                                    'aidash.run/task-layer=' + backend.binding['layer_id'], '-o', 'json'])
        if owners['items']:
            raise ValueError('Task Layer still has an execution writer')
    if controller._get('pod', name):
        if action != 'read-layer':
            raise ValueError('offline Task Layer is still mounted')
        args = ['exec', name, '-c', 'execution', '--'] + base_command('checkpoint-layer')
        yield backend.prepare_helper_exec(args)
        return

    # Once idle, the Task has only its PVC. A trusted read-only Pod can still
    # export the upper on the PVC's node without recreating an execution writer.
    binding = backend.binding
    manifest = json.dumps(binding, sort_keys=True)
    reader = 'layer-read-' + stint
    claim = controller.config['claim_name']
    from helper_protocol import IMAGE_BINARY, release
    config = controller.config
    static = release(config)[0] == 'rust'
    claim_obj = controller._get('pvc', claim)
    if claim_obj is None:
        # The Layer bytes are already gone (for example an operator deleted the
        # claim). A reader on the missing claim would stay Pending forever and
        # make the caller retry the same prune; report the loss as its own code.
        if controller._get('pod', reader):
            backend.kube(['delete', 'pod', reader, '--ignore-not-found', '--wait=false'])
        raise ExecutionPodError('layer_gone', 'Task Layer volume no longer exists')
    if writable:
        from task_pods import TaskPods

        # Recheck the claim actually selected for the writable mount.
        TaskPods._check_claim(binding, claim_obj)
    if writable or claim_obj.get('spec', {}).get('volumeName'):
        verify_claim(controller, claim_obj)
    spec = {
        'apiVersion': 'v1',
        'kind': 'Pod',
        'metadata': {
            'name': reader,
            'labels': {'aidash-sandbox': 'true', 'aidash.run/checkpoint': stint},
            'annotations': {'aidash.run/task-placement': manifest},
        },
        'spec': {
            'runtimeClassName': config['runtime_class'],
            'restartPolicy': 'Never',
            'activeDeadlineSeconds': 1860,
            'automountServiceAccountToken': False,
            'nodeSelector': config.get('node_selector', {}),
            'tolerations': config.get('tolerations', []),
            'volumes': [
                {'name': 'layer', 'persistentVolumeClaim': {'claimName': claim}}
            ],
            'containers': [
                {
                    'name': 'reader',
                    'image': config['helper_image'],
                    'command': [IMAGE_BINARY, 'checkpoint', 'wait', '1850'] if static else ['sleep', '1850'],
                    'env': [{'name': 'AIDASH_CHECKPOINT_PLACEMENT', 'value': manifest}],
                    'resources': {'limits': {'cpu': '250m', 'memory': '128Mi'}},
                    'securityContext': {
                        'runAsUser': 0,
                        'readOnlyRootFilesystem': True,
                        'allowPrivilegeEscalation': False,
                        'capabilities': {'drop': ['ALL'], 'add': ['DAC_OVERRIDE', 'FOWNER'] if writable else ['DAC_READ_SEARCH']},
                    },
                    'volumeMounts': [
                        {'name': 'layer', 'mountPath': '/task-layer', 'readOnly': not writable}
                    ],
                }
            ],
        },
    }
    if writable:
        spec['metadata']['labels']['aidash.run/layer-pruner'] = binding['layer_id']
    old = controller._get('pod', reader)
    if old:
        if old['metadata'].get('labels', {}).get('aidash.run/checkpoint') != stint:
            raise ValueError('checkpoint reader identity differs')
        legacy_claim_mount = any(
            volume.get('persistentVolumeClaim', {}).get('readOnly') is True
            for volume in old.get('spec', {}).get('volumes', []) if volume.get('name') == 'layer'
        )
        containers = old.get('spec', {}).get('containers', [])
        stale_base = containers and containers[0].get('image') != config['helper_image']
        if stale_base or old['metadata'].get('annotations', {}).get(
            'aidash.run/task-placement'
        ) != manifest or old.get('status', {}).get('phase') in ('Failed', 'Succeeded') or legacy_claim_mount:
            backend.kube(['delete', 'pod', reader, '--wait=true'])
            old = None
    if not old:
        backend.kube(['create', '-f', '-'], json.dumps(spec).encode())
    try:
        backend.kube(
            ['wait', '--for=condition=Ready', 'pod/' + reader, '--timeout=120s'], timeout=125
        )
        yield (
            [
                'exec',
                '-i',
                reader,
                '-c',
                'reader',
                '--',
                *([IMAGE_BINARY, 'checkpoint'] if static else ['python3', '-I', '/opt/aidash/layer_checkpoint.py']),
                action,
                manifest,
                str(int(time.time()) + READER_START_SECONDS),
            ],
            b'',
        )
    finally:
        backend.kube(['delete', 'pod', reader, '--ignore-not-found', '--wait=true'])


REGENERABLE = frozenset(('node_modules', 'target', '.venv', '__pycache__', 'dist', 'build', '.cache'))


def prune_layer(volume, receipt):
    """Called with the Task stopped and the exclusive layer mounted by this helper."""
    paths = json.load(receipt)
    if not isinstance(paths, dict):
        raise ValueError('invalid Fold cleanup receipt')
    paths = {'work/' + name: entry for name, entry in paths.items()}
    checked_links = {}

    def visit(parent, prefix):
        for name in os.listdir(parent):
            path = prefix + name
            info = os.stat(name, dir_fd=parent, follow_symlinks=False)
            if stat.S_ISDIR(info.st_mode):
                if name in REGENERABLE:
                    shutil.rmtree(name, dir_fd=parent)
                    continue
                child = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
                try:
                    visit(child, path + '/')
                finally:
                    os.close(child)
            elif path in paths:
                expected = paths[path]
                if isinstance(expected, dict):
                    content = expected['digest']
                    recorded = expected.get('ctime_ns')
                    identity = info.st_dev, info.st_ino
                    if recorded is not None and checked_links.get(identity, info.st_ctime_ns) != recorded:
                        continue
                    if info.st_nlink > 1:
                        checked_links.setdefault(identity, info.st_ctime_ns)
                else:
                    content = expected
                if stat.S_ISCHR(info.st_mode) and info.st_rdev == 0 and content is None:
                    os.unlink(name, dir_fd=parent)
                elif stat.S_ISREG(info.st_mode) and content is not None:
                    with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=parent), 'rb') as src:
                        if hashlib.file_digest(src, 'sha256').hexdigest() == content:
                            os.unlink(name, dir_fd=parent)
        os.fsync(parent)
    try:
        upper = os.open(volume / 'upper', os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        if not paths:
            parent = os.open(volume, os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                if _uninitialized(parent, 'upper'):
                    return
            finally:
                os.close(parent)
        raise
    try:
        # A stopped Task can rebuild this read-only lower from its pinned manifest.
        inherited = volume / 'inherited'
        if inherited.is_dir() and not inherited.is_symlink():
            shutil.rmtree(inherited)
        visit(upper, '')
    finally:
        os.close(upper)


def offline_operation(controller, route, request):
    from control import scratch_resource_name
    from execution_pod import ExecutionPodError

    backend = controller.backend
    binding = backend.binding
    action = 'prune-layer' if route == '/v2/layer/prune' else 'usage-layer'
    if route == '/v2/layer/prune':
        if 'confirm_missing' in request and type(request['confirm_missing']) is not bool:
            raise ValueError('invalid confirm_missing flag')
        if request.get('confirm_missing') is True:
            allowed_keys = {'confirm_missing', 'scratch_space_id', '_expected_pod_names'}
            if 'digest' in request or set(request) - allowed_keys:
                raise ValueError('confirm_missing request must not include digest or extra fields')
            pods = backend.kube_json(['get', 'pods', '-o', 'json'])
            meta_list = (pods.get('metadata') or {}) if isinstance(pods, dict) else {}
            if (not isinstance(pods, dict)
                    or not isinstance(pods.get('items'), list)
                    or meta_list.get('continue')
                    or meta_list.get('remainingItemCount')):
                raise RuntimeError('incomplete Task Pod list during confirm_missing')
            claim_name = controller.config['claim_name']
            expected_names = set(
                request.get('_expected_pod_names') or (scratch_resource_name(request['scratch_space_id']),)
            )
            if any(_pod_uses_layer(pod, claim_name, binding['layer_id'], expected_names) for pod in pods['items']):
                raise ValueError('Task Layer still has a Pod or reader using its volume')
            if controller._get('pod', scratch_resource_name(request['scratch_space_id'])):
                raise ValueError('Task Pod must stop before pruning')
            claim = controller._get('pvc', claim_name)
            if claim is None:
                raise ExecutionPodError('layer_gone', 'Task Layer volume no longer exists')
            raise ExecutionPodError('layer_present', 'Task Layer volume still exists')
    ident = str(uuid5(UUID(binding['layer_id']), action + str(binding['task_generation'])))
    try:
        return _offline_operation(controller, backend, action, ident, request)
    except Exception as error:
        # The volume is gone, so it holds no bytes; usage is zero rather than stale.
        if action == 'usage-layer' and isinstance(error, ExecutionPodError) and error.code == 'layer_gone':
            return {'bytes': 0}
        raise


def _offline_operation(controller, backend, action, ident, request):
    from control import scratch_resource_name
    from base_transfer import active_transfer
    from node_cache import digest

    binding = backend.binding
    name = scratch_resource_name(request['scratch_space_id'])
    with archive_command(controller, name, ident, action) as (args, _):
        if action == 'prune-layer':
            folder = backend.runner.task_pods.staging(binding)
            with active_transfer(folder), (folder / digest(request['digest'])).open('rb') as receipt:
                result = subprocess.run(backend.command + args, env=backend.environment,
                                        stdin=receipt, capture_output=True, timeout=1800, check=True)
        else:
            result = subprocess.run(backend.command + args, env=backend.environment,
                                    capture_output=True, timeout=60, check=True)
    return json.loads(result.stdout)


def never_bound(backend, claim):
    """A Pending first consumer has no upper to archive.

    Kubernetes marks a claim bind-completed once it binds and never unmarks
    it; a claim that lost its volume is Lost, not Pending.
    """
    meta = claim.get('metadata') or {}
    labels = meta.get('labels') or {}
    binding = backend.binding
    return not (claim.get('status', {}).get('phase') != 'Pending'
                or claim.get('spec', {}).get('volumeName')
                or meta.get('deletionTimestamp')
                or 'pv.kubernetes.io/bind-completed' in (meta.get('annotations') or {})
                or labels.get('aidash.run/task-layer') != binding['layer_id']
                or labels.get('aidash.run/scratch-space') != binding['scratch_space_id'])


def checkpoint(controller, route, request):
    """The Task Layer routes the execution controller serves: prune, usage and quiesce."""
    if route in ('/v2/layer/prune', '/v2/layer/usage'):
        return offline_operation(controller, route, request)
    if route == '/v2/layer/quiesce':
        space = request['scratch_space_id']
        now = time.time()
        with controller._space_lock(space):
            controller._ensure_journal_index()
            with controller.lock:
                active = controller.foreground_jobs.get(space, 0)
                viewed = any(end > now for end in controller.viewers.get(space, {}).values())
            if active or viewed or controller._background_hold(space, now):
                return {'quiescent': False}
            controller.stop(space, reason='stint_rebase')
            return {'quiescent': True}
    raise ValueError('unknown Task Layer route')


STREAM_CHUNK = 1 << 20
STREAM_SECONDS = 1800


def empty_archive():
    """What `archive` writes for an upper that was never created."""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w|', format=tarfile.PAX_FORMAT):
        pass
    return buffer.getvalue()


class ArchiveStream:
    """A Task Layer archive the Runner sends as it reads it, never staging a copy (#1731).

    `chunks` yields the archive bytes and raises if the read fails after the
    first byte; the response then ends without its last chunk, so the server
    never takes a cut archive for a whole one.
    """

    content_type = 'application/x-tar'

    def __init__(self, chunks, stack=None):
        self.chunks = chunks
        self._stack = stack

    def close(self):
        close = getattr(self.chunks, 'close', None)
        try:
            if close is not None:
                close()
        finally:
            # Closing an unstarted generator skips its finally block.
            if self._stack is not None:
                self._stack.close()


def stream_archive(controller, name, ident):
    """Open the archive of the Task Layer upper; every refusal comes before the first byte."""
    from contextlib import ExitStack
    import threading
    from execution_pod import ExecutionPodError

    backend = controller.backend
    claim = controller._get('pvc', controller.config['claim_name'])
    if claim is None or (claim.get('metadata') or {}).get('deletionTimestamp'):
        raise ExecutionPodError('layer_gone', 'Task Layer volume no longer exists')
    if not claim.get('spec', {}).get('volumeName'):
        if never_bound(backend, claim):
            # Leave WaitForFirstConsumer intact for the next Pod to bind.
            return ArchiveStream(iter([empty_archive()]))
        raise ValueError('Task Layer volume unavailable')
    verify_claim(controller, claim)
    stack = ExitStack()
    try:
        args, bundle = stack.enter_context(archive_command(controller, name, ident))
        errors = stack.enter_context(tempfile.TemporaryFile())
        process = subprocess.Popen(backend.command + args, env=backend.environment,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors)
        stack.callback(process.stdout.close)
        stack.callback(process.wait)
        stack.callback(process.kill)
        timer = threading.Timer(STREAM_SECONDS, process.kill)
        timer.daemon = True
        timer.start()
        stack.callback(timer.cancel)

        def feed():
            try:
                process.stdin.write(bundle or b'')
            except OSError:
                pass
            finally:
                try:
                    process.stdin.close()
                except OSError:
                    pass

        threading.Thread(target=feed, daemon=True, name='layer-archive-input').start()

        def failed():
            errors.seek(0)
            detail = errors.read()[-2000:].decode(errors='replace').strip()
            return RuntimeError('Task Layer archive read failed (exit %s)%s' % (
                process.returncode, ': ' + detail if detail else ''))

        first = process.stdout.read1(STREAM_CHUNK)
        if not first:
            process.wait()
            raise failed()
    except BaseException:
        stack.close()
        raise

    def chunks():
        try:
            yield first
            while True:
                data = process.stdout.read1(STREAM_CHUNK)
                if not data:
                    break
                yield data
            if process.wait() != 0:
                raise failed()
        finally:
            stack.close()

    return ArchiveStream(chunks(), stack)


if __name__ == '__main__':
    if sys.argv[1:2] and sys.argv[1] in ('read-layer', 'prune-layer', 'usage-layer'):
        if json.loads(sys.argv[2]) != json.loads(
            os.environ['AIDASH_CHECKPOINT_PLACEMENT']
        ) or time.time() >= int(sys.argv[3]):
            raise SystemExit('stale checkpoint reader generation')
        if sys.argv[1] == 'read-layer':
            archive('/task-layer/upper', sys.stdout.buffer, allow_uninitialized=True)
        else:
            if sys.argv[1] == 'prune-layer':
                lease = os.open('/task-layer', os.O_DIRECTORY | os.O_NOFOLLOW)
                try:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    prune_layer(Path('/task-layer'), sys.stdin.buffer)
                finally:
                    os.close(lease)
            stats = os.statvfs('/task-layer')
            print(json.dumps({'bytes': (stats.f_blocks - stats.f_bfree) * stats.f_frsize}))
    else:
        archive('/scratch-system/upper', sys.stdout.buffer)
