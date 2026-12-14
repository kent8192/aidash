"""Stream a Task Layer's upper directory to the trusted Runner journal at Stint end."""

from contextlib import contextmanager
import base64
import fcntl
import hashlib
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


def archive(root, output, *, allow_uninitialized=False):
    """PAX keeps file metadata and xattrs; overlay whiteouts are device entries."""
    links = {}
    observed = {}

    def version(info):
        return info.st_dev, info.st_ino, info.st_ctime_ns, info.st_size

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
        observed[path] = version(info)
        item = header(path, info)
        if stat.S_ISREG(info.st_mode):
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            with os.fdopen(os.open(name, flags, dir_fd=parent), 'rb') as source:
                if version(os.fstat(source.fileno())) != version(info):
                    raise ValueError('Task Layer changed during snapshot')
                key = info.st_dev, info.st_ino
                first = links.get(key)
                if first is not None:
                    item.type = tarfile.LNKTYPE
                    item.linkname, offset, prior = first
                    if prior != version(info):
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
                        links[key] = path, offset, version(info)
                if version(os.fstat(source.fileno())) != version(info):
                    raise ValueError('Task Layer changed during snapshot')
        elif stat.S_ISDIR(info.st_mode):
            fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            try:
                if version(os.fstat(fd)) != version(info):
                    raise ValueError('Task Layer changed during snapshot')
                item.type = tarfile.DIRTYPE
                attributes(item, fd)
                tar.addfile(item)
                for child in sorted(os.listdir(fd)):
                    visit(tar, fd, child, path + '/' + child)
                if version(os.fstat(fd)) != version(info):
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
        if version(os.stat(name, dir_fd=parent, follow_symlinks=False)) != version(info):
            raise ValueError('Task Layer changed during snapshot')

    def verify(parent, name, path):
        info = os.stat(name, dir_fd=parent, follow_symlinks=False)
        if observed.get(path) != version(info):
            raise ValueError('Task Layer changed during snapshot')
        if stat.S_ISDIR(info.st_mode):
            child = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            try:
                if version(os.fstat(child)) != version(info):
                    raise ValueError('Task Layer changed during snapshot')
                for entry in os.listdir(child):
                    verify(child, entry, path + '/' + entry)
                if version(os.fstat(child)) != version(info):
                    raise ValueError('Task Layer changed during snapshot')
            finally:
                os.close(child)

    root = Path(root)
    parent = os.open(root.parent, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        if allow_uninitialized:
            entries = set(os.listdir(parent))
            if root.name not in entries and entries <= {'lost+found', '.space-reserve'}:
                # A failed first startup can stop before the upper exists. An
                # initialized layer has other state and must still have an upper.
                with tarfile.open(fileobj=output, mode='w|', format=tarfile.PAX_FORMAT):
                    pass
                return
        with tarfile.open(fileobj=output, mode='w|', format=tarfile.PAX_FORMAT) as tar:
            visit(tar, parent, root.name, '.')
        # Every recorded inode version must span the instant between the two walks.
        verify(parent, root.name, '.')
    finally:
        os.close(parent)


def local_disk(controller, claim):
    profile = controller.config.get('storage_profile', 'auto')
    if profile not in ('auto', 'local', 'network'):
        raise ValueError('invalid Task Layer storage profile')
    if profile != 'auto':
        return profile == 'local'
    pv = controller._get('pv', claim['spec']['volumeName'])
    if not pv or pv['spec']['claimRef']['uid'] != claim['metadata']['uid']:
        raise ValueError('unconfirmed Task Layer volume')
    spec = pv['spec']
    return (
        'hostPath' in spec
        or 'local' in spec
        or spec.get('csi', {}).get('driver') in ('topolvm.io', 'local.csi.openebs.io')
    )


@contextmanager
def archive_command(controller, name, stint, action="read-layer"):
    from execution_pod import base_command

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
    config = controller.config
    if controller._get('pvc', claim) is None:
        # The Layer bytes are already gone (for example an operator deleted the
        # claim). A reader on the missing claim would stay Pending forever and
        # make the caller retry the same prune; report the loss as its own code.
        from execution_pod import ExecutionPodError
        if controller._get('pod', reader):
            backend.kube(['delete', 'pod', reader, '--ignore-not-found', '--wait=false'])
        raise ExecutionPodError('layer_gone', 'Task Layer volume no longer exists')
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
                    'command': ['sleep', '1850'],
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
        if old['metadata'].get('annotations', {}).get(
            'aidash.run/task-placement'
        ) != manifest or old.get('status', {}).get('phase') in ('Failed', 'Succeeded') or legacy_claim_mount:
            backend.kube(['delete', 'pod', reader, '--wait=true'])
            old = None
    if not old:
        backend.kube(['create', '-f', '-'], json.dumps(spec).encode())
    keep = False
    try:
        backend.kube(
            ['wait', '--for=condition=Ready', 'pod/' + reader, '--timeout=120s'], timeout=125
        )
        key = (binding['pod_id'], binding['pod_generation'])
        deadline = backend.runner.task_pods.deadlines.get(key, 0)
        if deadline <= time.time() + 1:
            from execution_pod import stale_generation

            keep = True
            raise stale_generation(
                'checkpoint_reader_lease_short', 'renew the checkpoint reader lease',
                pod_id=key[0], pod_generation=key[1], lease_expires_at=deadline or None,
                now=int(time.time()),
            )
        yield (
            [
                'exec',
                '-i',
                reader,
                '-c',
                'reader',
                '--',
                'python3',
                '-I',
                '/opt/aidash/layer_checkpoint.py',
                action,
                manifest,
                str(deadline),
            ],
            b'',
        )
    finally:
        if not keep:
            backend.kube(['delete', 'pod', reader, '--ignore-not-found', '--wait=true'])


def manifest_page(data, offset):
    """Return upper entries and immutable byte ranges in the verified snapshot."""
    if type(offset) is not int or not 0 <= offset <= data.stat().st_size:
        raise ValueError('invalid snapshot offset')
    entries = []
    with data.open('rb') as source:
        source.seek(offset)
        if not source.read(512).strip(b'\0'):
            return {'entries': [], 'next': None}
        source.seek(offset)
        # A page always starts at the first header (including PAX extensions).
        with tarfile.open(fileobj=source, mode='r:') as tar:
            for member in tar:
                path = member.name.removeprefix('./')
                if path == '.':
                    continue
                if not path or any(p in ('', '.', '..') for p in path.split('/')):
                    raise ValueError('invalid layer member path')
                entry = {'path': path}
                if member.isfile():
                    entry.update(kind='file', size=member.size, offset=member.offset_data)
                elif member.islnk() and 'AIDASH.file_offset' in member.pax_headers:
                    pos = int(member.pax_headers['AIDASH.file_offset'])
                    size = int(member.pax_headers['AIDASH.file_size'])
                    if not 0 <= pos <= pos + size <= member.offset:
                        raise ValueError('invalid hard link snapshot range')
                    entry.update(kind='file', offset=pos, size=size)
                elif member.ischr() and (member.devmajor, member.devminor) == (0, 0):
                    entry['kind'] = 'deleted'
                elif member.isdir():
                    opaque = any(member.pax_headers.get('AIDASH.xattr.' + prefix + '.overlay.opaque') == 'eQ=='
                                 for prefix in ('trusted', 'user'))
                    entry['kind'] = 'opaque' if opaque else 'directory'
                else:
                    entry['kind'] = 'unsupported'
                entry['metadata'] = {
                    'mode': member.mode, 'uid': member.uid, 'gid': member.gid,
                    'ctime_ns': int(member.pax_headers.get('AIDASH.ctime_ns', '0')) or None,
                    'mtime': member.mtime, 'symlink': member.linkname if member.issym() else None,
                    'hardlink': member.linkname.removeprefix('./') if member.islnk() else None,
                    'fifo': member.isfifo(),
                    'xattrs': {key.removeprefix('AIDASH.xattr.'): val for key, val in member.pax_headers.items()
                               if key.startswith('AIDASH.xattr.user.') and not key.startswith('AIDASH.xattr.user.overlay.')},
                }
                entries.append(entry)
                if len(entries) == 512:
                    return {'entries': entries, 'next': tar.offset}
    return {'entries': entries, 'next': None}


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
    # A stopped Task can rebuild this read-only lower from its pinned manifest.
    inherited = volume / 'inherited'
    if inherited.is_dir() and not inherited.is_symlink():
        shutil.rmtree(inherited)
    upper = os.open(volume / 'upper', os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        visit(upper, '')
    finally:
        os.close(upper)


def offline_operation(controller, route, request):
    backend = controller.backend
    binding = backend.binding
    action = 'prune-layer' if route == '/v2/layer/prune' else 'usage-layer'
    ident = str(uuid5(UUID(binding['layer_id']), action + str(binding['task_generation'])))
    try:
        return _offline_operation(controller, backend, action, ident, request)
    except Exception as error:
        from execution_pod import ExecutionPodError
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
    """A Pending first consumer has no local upper to archive."""
    meta = claim.get('metadata') or {}
    labels = meta.get('labels') or {}
    binding = backend.binding
    if (claim.get('status', {}).get('phase') != 'Pending'
            or claim.get('spec', {}).get('volumeName')
            or meta.get('deletionTimestamp')
            or 'pv.kubernetes.io/bind-completed' in (meta.get('annotations') or {})
            or labels.get('aidash.run/task-layer') != binding['layer_id']
            or labels.get('aidash.run/scratch-space') != binding['scratch_space_id']):
        return False
    for path in backend.root.parent.glob('task-*/execution-v2-spaces/*.json'):
        state = json.loads(path.read_bytes())
        if state.get('volume') or state.get('guard') or state.get('admitted_pod_uid'):
            return False
    return True


def waiting_release_archive(folder, binding):
    """Name the archive wait_release::release_snapshot_id keeps for this placement."""
    key = 'waiting-release:{pod_id}:{pod_generation}:{task_generation}'.format(**binding)
    return folder / 'checkpoints' / (str(uuid5(UUID(binding['layer_id']), key)) + '.tar')


def reclaim_waiting_release(folder, binding):
    """Drop a retained release archive once its placement can no longer use it.

    The server retries a deferred purge with the same placement and releases
    the archive itself after a confirmed delete. A Task that wakes or ends
    first never comes back for it. TaskPods calls this when a newer generation
    adopts the Pod (the woken incarnation ended; the fence then refuses the old
    placement) or when a delete is confirmed (Ended Task Layer cleanup or
    another release path removes the Task Pod row). An unconfirmed purge keeps
    the archive, so the only copy survives while deletion is pending.
    """
    from runner_journal import sync_directory

    if binding.get('task_id') is None:
        return
    data = waiting_release_archive(folder, binding)
    marker = data.with_suffix('.json')
    if data.exists() or marker.exists():
        data.unlink(missing_ok=True)
        marker.unlink(missing_ok=True)
        sync_directory(data.parent)


def _snapshot_during_purge(backend, space, data, marker):
    """Give a Fold its own handle to the waiting owner's immutable archive."""
    from control import scratch_resource_name
    from runner_journal import save

    # TaskPods holds the Pod lock and has checked the placement and lease.
    # The purge record belongs to this incarnation, even after a restart.
    journal = backend.root / 'execution-v2-spaces' / (scratch_resource_name(space) + '.json')
    if not journal.is_file():
        return None
    state = json.loads(journal.read_bytes())
    volume = state.get('volume') or {}
    if (state.get('scratch_space_id') != space or state.get('purging') is not True
            or state.get('purged') is not False or not volume.get('uid') or not volume.get('name')):
        return None

    # Match wait_release::release_snapshot_id. Never search older generations.
    binding = backend.binding
    archive_path = waiting_release_archive(backend.root.parent, binding)
    owner = archive_path.stem
    receipt = data.with_name(owner + '.json')
    if archive_path == data or not archive_path.is_file() or not receipt.is_file():
        return None
    result = json.loads(receipt.read_bytes())
    identified = 'layer_id' in result or 'stint_id' in result
    if identified and (result.get('layer_id') != binding['layer_id'] or result.get('stint_id') != owner):
        raise ValueError('waiting snapshot identity mismatch')
    with archive_path.open('rb') as source:
        if (result.get('local') is not True or result.get('bytes') != os.fstat(source.fileno()).st_size
                or result.get('digest') != hashlib.file_digest(source, 'sha256').hexdigest()):
            raise ValueError('waiting snapshot integrity check failed')

    # Releases unlink only their own names. Retry a crash between link and
    # marker publication only if the existing file is the same archive.
    try:
        os.link(archive_path, data)
    except FileExistsError:
        if not archive_path.samefile(data):
            raise
    # Older receipts have no identity. Preserve their format and keep the
    # owner's receipt intact when the two Stints share the archive.
    save(marker, dict(result, stint_id=data.stem) if identified else result)
    return {k: result[k] for k in ('local', 'digest', 'bytes', 'versions') if k in result}


def checkpoint(controller, route, request):
    from control import scratch_resource_name
    from runner_journal import save, sync_directory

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
    stint = str(UUID(request['stint_id']))
    backend = controller.backend
    directory = backend.root.parent / 'checkpoints'
    directory.mkdir(mode=0o700, exist_ok=True)
    data = directory / (stint + '.tar')
    marker = directory / (stint + '.json')
    if route == '/v2/layer/release':
        data.unlink(missing_ok=True)
        marker.unlink(missing_ok=True)
        sync_directory(directory)
        return {'released': True}
    if route == '/v2/layer/manifest':
        return manifest_page(data, request['offset'])
    if route == '/v2/layer/read':
        offset = request['offset']
        if type(offset) is not int or not 0 <= offset <= data.stat().st_size:
            raise ValueError('invalid checkpoint offset')
        limit = request.get('limit', 1 << 20)
        if type(limit) is not int or not 1 <= limit <= 1 << 20:
            raise ValueError('invalid checkpoint chunk size')
        with data.open('rb') as source:
            source.seek(offset)
            return {'data': base64.b64encode(source.read(limit)).decode('ascii')}
    if marker.is_file() and data.is_file():
        result = json.loads(marker.read_bytes())
        if 'layer_id' in result or 'stint_id' in result:
            if result.get('layer_id') != backend.binding['layer_id'] or result.get('stint_id') != stint:
                raise ValueError('checkpoint identity mismatch')
            return {k: result[k] for k in ('local', 'digest', 'bytes', 'versions') if k in result}
        return result
    claim = controller._get('pvc', controller.config['claim_name'])
    if claim is None and request.get('snapshot') is True:
        retained = _snapshot_during_purge(backend, request['scratch_space_id'], data, marker)
        if retained is not None:
            return retained
    if not claim or not claim.get('spec', {}).get('volumeName'):
        if claim and request.get('snapshot') is not True and never_bound(backend, claim):
            # Leave WaitForFirstConsumer intact for the next Pod to bind.
            return {'local': False}
        raise ValueError('Task Layer volume unavailable')
    if request.get('snapshot') is not True and not local_disk(controller, claim):
        return {'local': False}
    name = scratch_resource_name(request['scratch_space_id'])
    with tempfile.NamedTemporaryFile(dir=directory, delete=False) as temp:
        temporary = Path(temp.name)
    try:
        with (
            temporary.open('wb') as out,
            archive_command(controller, name, stint) as (args, bundle),
        ):
            subprocess.run(
                backend.command + args,
                env=backend.environment,
                input=bundle or b'',
                stdout=out,
                timeout=1800,
                check=True,
            )
            out.flush()
            os.fsync(out.fileno())
        with temporary.open('rb') as source:
            checksum = hashlib.file_digest(source, 'sha256').hexdigest()
        result = {'local': True, 'digest': checksum, 'bytes': temporary.stat().st_size}
        os.replace(temporary, data)
        save(marker, result)
        return result
    finally:
        temporary.unlink(missing_ok=True)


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
