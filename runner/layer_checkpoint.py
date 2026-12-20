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


def claim_identity_path(backend):
    binding = getattr(backend, 'binding', None)
    root = getattr(backend, 'root', None)
    if not isinstance(binding, dict) or not isinstance(root, Path):
        return None
    return root.parent / 'claim.json'


def load_claim_identity(backend):
    path = claim_identity_path(backend)
    if path is None:
        return None
    try:
        data = json.loads(path.read_bytes())
    except FileNotFoundError:
        return None
    if not isinstance(data, dict):
        raise ValueError('invalid Task Layer claim identity record')
    return data


def _claim_labels_match(claim, binding):
    labels = (claim.get('metadata') or {}).get('labels') or {}
    if 'aidash.run/task-layer' in labels and labels['aidash.run/task-layer'] != binding['layer_id']:
        return False
    if 'aidash.run/scratch-space' in labels and labels['aidash.run/scratch-space'] != binding['scratch_space_id']:
        return False
    return True


def _pv_matches_claim(controller, claim_uid, volume_name, *, expected_volume_uid=None, pv=None):
    if pv is None:
        pv = controller._get('pv', volume_name)
    if expected_volume_uid is not None:
        if (not pv or (pv.get('metadata') or {}).get('uid') != expected_volume_uid
                or (pv.get('spec') or {}).get('claimRef', {}).get('uid') != claim_uid):
            return False, None
        return True, expected_volume_uid
    if pv is None:
        return True, None
    spec_pv = pv.get('spec') or {}
    if 'claimRef' in spec_pv or pv.get('kind') == 'PersistentVolume':
        if spec_pv.get('claimRef', {}).get('uid') != claim_uid:
            return False, None
        uid = (pv.get('metadata') or {}).get('uid')
        return True, uid if isinstance(uid, str) and uid else None
    return True, None


def verify_or_record_claim(controller, claim, *, pv=None):
    from execution_pod import ExecutionPodError
    from runner_journal import save

    path = claim_identity_path(controller.backend)
    if path is None:
        return None
    binding = controller.backend.binding
    claim_name = controller.config['claim_name']
    meta = claim.get('metadata') or {}
    spec = claim.get('spec') or {}
    status = claim.get('status') or {}
    claim_uid = meta.get('uid')
    volume_name = spec.get('volumeName')
    existing = load_claim_identity(controller.backend)
    if not _claim_labels_match(claim, binding):
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim labels do not match placement')
    if existing is not None:
        if (existing.get('layer_id') != binding['layer_id']
                or existing.get('scratch_space_id') != binding['scratch_space_id']
                or existing.get('claim_name') != claim_name
                or not isinstance(claim_uid, str) or not claim_uid
                or claim_uid != existing.get('claim_uid')
                or status.get('phase') == 'Lost'
                or not isinstance(volume_name, str) or not volume_name
                or volume_name != existing.get('volume_name')):
            raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim identity does not match recorded volume')
        ok, pv_uid = _pv_matches_claim(
            controller, claim_uid, volume_name,
            expected_volume_uid=existing.get('volume_uid'), pv=pv,
        )
        if not ok:
            raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer backing volume identity does not match')
        if existing.get('volume_uid') is None and pv_uid is not None:
            updated = dict(existing, volume_uid=pv_uid)
            save(path, updated)
            return updated
        return existing
    if (not isinstance(claim_uid, str) or not claim_uid
            or status.get('phase') == 'Lost'
            or not isinstance(volume_name, str) or not volume_name):
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim identity is incomplete')
    ok, pv_uid = _pv_matches_claim(controller, claim_uid, volume_name, pv=pv)
    if not ok:
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer backing volume does not match claim')
    record_value = {
        'layer_id': binding['layer_id'],
        'scratch_space_id': binding['scratch_space_id'],
        'claim_name': claim_name,
        'claim_uid': claim_uid,
        'volume_name': volume_name,
        'volume_uid': pv_uid,
    }
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    save(path, record_value)
    return record_value


def _parse_versions(value):
    if not isinstance(value, dict) or set(value) != {'base', 'inherited'}:
        raise ValueError('invalid checkpoint versions')
    base = value['base']
    inherited = value['inherited']
    if not isinstance(base, str) or str(UUID(base)) != base:
        raise ValueError('invalid checkpoint base version')
    if inherited is not None and (not isinstance(inherited, str) or str(UUID(inherited)) != inherited):
        raise ValueError('invalid checkpoint inherited version')
    return {'base': base, 'inherited': inherited}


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


def _verify_legacy_claim_for_prune(controller, claim_obj):
    from execution_pod import ExecutionPodError

    backend = controller.backend
    binding = backend.binding
    meta = claim_obj.get('metadata') or {}
    labels = meta.get('labels') or {}
    spec = claim_obj.get('spec') or {}
    status = claim_obj.get('status') or {}
    claim_uid = meta.get('uid')
    volume_name = spec.get('volumeName')
    if (labels.get('aidash.run/task-layer') != binding['layer_id']
            or labels.get('aidash.run/scratch-space') != binding['scratch_space_id']
            or status.get('phase') == 'Lost'
            or not isinstance(claim_uid, str) or not claim_uid
            or not isinstance(volume_name, str) or not volume_name):
        raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer volume identity cannot be confirmed')
    for path in backend.root.parent.glob('task-*/execution-v2-spaces/*.json'):
        state = json.loads(path.read_bytes())
        recorded_volume = state.get('volume')
        if recorded_volume:
            if volume_name != recorded_volume.get('name'):
                raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer claim volume does not match recorded space volume')
            ok, _ = _pv_matches_claim(
                controller, claim_uid, volume_name,
                expected_volume_uid=recorded_volume.get('uid'),
            )
            if not ok:
                raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer backing volume does not match recorded space volume')
    return verify_or_record_claim(controller, claim_obj)


def inspect_claim_status(controller):
    claim = controller._get('pvc', controller.config['claim_name'])
    if claim is None:
        return 'missing'
    binding = controller.backend.binding
    if not _claim_labels_match(claim, binding):
        return 'unidentified'
    existing = load_claim_identity(controller.backend)
    meta = claim.get('metadata') or {}
    spec = claim.get('spec') or {}
    status = claim.get('status') or {}
    claim_uid = meta.get('uid')
    volume_name = spec.get('volumeName')
    if existing is None:
        is_unbound = (
            status.get('phase') == 'Pending'
            and not volume_name
            and not meta.get('deletionTimestamp')
            and 'pv.kubernetes.io/bind-completed' not in (meta.get('annotations') or {})
        )
        if is_unbound:
            return 'unbound'
        # Only the normal delivery path may establish identity for a placement
        # created before claim UIDs were recorded. A returned PVC never can.
        labels = meta.get('labels') or {}
        if (volume_name and claim_uid and status.get('phase') == 'Bound'
                and not meta.get('deletionTimestamp')
                and labels.get('aidash.run/task-layer') == binding['layer_id']
                and labels.get('aidash.run/scratch-space') == binding['scratch_space_id']):
            return 'legacy'
        return 'unidentified'
    expected_pv_uid = existing.get('volume_uid')
    if status.get('phase') != 'Bound' or meta.get('deletionTimestamp'):
        return 'unidentified'
    if (existing.get('layer_id') != binding['layer_id']
            or existing.get('scratch_space_id') != binding['scratch_space_id']
            or existing.get('claim_name') != controller.config['claim_name']
            or not isinstance(claim_uid, str) or not claim_uid
            or claim_uid != existing.get('claim_uid')
            or status.get('phase') == 'Lost'
            or not isinstance(volume_name, str) or not volume_name
            or volume_name != existing.get('volume_name')
            or not isinstance(expected_pv_uid, str) or not expected_pv_uid):
        return 'unidentified'
    ok, _ = _pv_matches_claim(
        controller, claim_uid, volume_name,
        expected_volume_uid=expected_pv_uid,
    )
    return 'original' if ok else 'unidentified'


def _inspect_regular_file(path, *, read_bytes=False):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return None, None
    with os.fdopen(fd, 'rb') as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ValueError('checkpoint archive path is not a regular file')
        # Preserve oversized markers as opaque chunks without parsing them.
        if read_bytes and info.st_size <= 1 << 20:
            raw = source.read((1 << 20) + 1)
            return {'digest': hashlib.sha256(raw).hexdigest(), 'bytes': len(raw)}, raw
        digest_hex = hashlib.file_digest(source, 'sha256').hexdigest()
        return {'digest': digest_hex, 'bytes': info.st_size}, None


def inspect_archive_state(directory, layer_id, stint):
    try:
        info = directory.lstat()
    except FileNotFoundError:
        return {'data': None, 'marker': None, 'verified': False, 'versions': None}
    if not stat.S_ISDIR(info.st_mode):
        raise ValueError('invalid checkpoints directory')
    data, _ = _inspect_regular_file(directory / (stint + '.tar'))
    marker, raw_marker = _inspect_regular_file(directory / (stint + '.json'), read_bytes=True)
    verified = False
    versions = None
    if data is not None and marker is not None and raw_marker is not None:
        try:
            parsed = json.loads(raw_marker.decode('utf-8'))
        except (UnicodeDecodeError, ValueError, RecursionError):
            parsed = None
        if isinstance(parsed, dict) and 'versions' in parsed:
            try:
                versions = _parse_versions(parsed['versions'])
            except ValueError:
                parsed = None
                versions = None
        if (isinstance(parsed, dict)
                and parsed.get('local') is True
                and type(parsed.get('bytes')) is int
                and parsed['bytes'] == data['bytes']
                and isinstance(parsed.get('digest'), str)
                and parsed['digest'] == data['digest']
                and parsed.get('layer_id') == layer_id
                and parsed.get('stint_id') == stint):
            verified = True
        else:
            versions = None
    return {'data': data, 'marker': marker, 'verified': verified, 'versions': versions}


def read_archive_chunk(target, offset, limit):
    """One base64 chunk of a checkpoint file, never following a link."""
    fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ValueError('checkpoint path is not a regular file')
        if type(offset) is not int or not 0 <= offset <= info.st_size:
            raise ValueError('invalid checkpoint offset')
        if type(limit) is not int or not 1 <= limit <= 1 << 20:
            raise ValueError('invalid checkpoint chunk size')
        source.seek(offset)
        return base64.b64encode(source.read(limit)).decode('ascii')


@contextmanager
def archive_command(controller, name, stint, action="read-layer", *, require_placement_marker=True):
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
        if not require_placement_marker:
            raise ExecutionPodError('unconfirmed_layer_volume', 'Task Layer placement marker is missing')
        if claim_identity_path(backend) is not None:
            if load_claim_identity(backend) is not None:
                verify_or_record_claim(controller, claim_obj)
            else:
                _verify_legacy_claim_for_prune(controller, claim_obj)
    elif claim_obj.get('spec', {}).get('volumeName'):
        verify_or_record_claim(controller, claim_obj)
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
                *([IMAGE_BINARY, 'checkpoint'] if static else ['python3', '-I', '/opt/aidash/layer_checkpoint.py']),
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
            allowed_keys = {
                'placement', 'lease_expires_at', 'confirm_missing',
                'scratch_space_id', '_has_placement_marker', '_expected_pod_names',
            }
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
    require_marker = request.get('_has_placement_marker', True)
    with archive_command(controller, name, ident, action, require_placement_marker=require_marker) as (args, _):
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
    claim_path = claim_identity_path(backend)
    if claim_path is not None and claim_path.exists():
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
    from execution_pod import ExecutionPodError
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
    if route == '/v2/layer/checkpoint':
        if 'inspect_only' in request and type(request['inspect_only']) is not bool:
            raise ValueError('invalid inspect_only flag')
        if request.get('inspect_only') is True and request.get('snapshot') is True:
            raise ValueError('inspect_only cannot be combined with snapshot')
    stint = str(UUID(request['stint_id']))
    backend = controller.backend
    directory = backend.root.parent / 'checkpoints'
    data = directory / (stint + '.tar')
    marker = directory / (stint + '.json')
    if route == '/v2/layer/checkpoint' and request.get('inspect_only') is True:
        claim_state = inspect_claim_status(controller)
        archive_state = inspect_archive_state(directory, backend.binding['layer_id'], stint)
        reply = {
            'claim': claim_state,
            'data': archive_state['data'],
            'marker': archive_state['marker'],
            'verified': archive_state['verified'],
        }
        if archive_state['verified'] and archive_state['versions'] is not None:
            reply['versions'] = archive_state['versions']
        return reply
    directory.mkdir(mode=0o700, exist_ok=True)
    if route == '/v2/layer/release':
        data.unlink(missing_ok=True)
        marker.unlink(missing_ok=True)
        sync_directory(directory)
        return {'released': True}
    if route == '/v2/layer/manifest':
        return manifest_page(data, request['offset'])
    if route == '/v2/layer/read':
        if 'marker' in request and type(request['marker']) is not bool:
            raise ValueError('invalid checkpoint marker flag')
        target = marker if request.get('marker') is True else data
        return {'data': read_archive_chunk(target, request['offset'], request.get('limit', 1 << 20))}
    existing = inspect_archive_state(directory, backend.binding['layer_id'], stint)
    if existing['verified']:
        reply = {
            'local': True,
            'digest': existing['data']['digest'],
            'bytes': existing['data']['bytes'],
        }
        if existing['versions'] is not None:
            reply['versions'] = existing['versions']
        return reply
    versions = _parse_versions(request['versions']) if 'versions' in request else None
    claim = controller._get('pvc', controller.config['claim_name'])
    if claim is None and request.get('snapshot') is True:
        retained = _snapshot_during_purge(backend, request['scratch_space_id'], data, marker)
        if retained is not None:
            return retained
    if claim is None and request.get('snapshot') is not True:
        raise ExecutionPodError('layer_gone', 'Task Layer volume no longer exists')
    if not claim or not claim.get('spec', {}).get('volumeName'):
        if claim and request.get('snapshot') is not True and never_bound(backend, claim):
            # Leave WaitForFirstConsumer intact for the next Pod to bind.
            return {'local': False}
        raise ValueError('Task Layer volume unavailable')
    verify_or_record_claim(controller, claim)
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
        size = temporary.stat().st_size
        marker_payload = {
            'local': True,
            'digest': checksum,
            'bytes': size,
            'layer_id': backend.binding['layer_id'],
            'stint_id': stint,
        }
        if versions is not None:
            marker_payload['versions'] = versions
        os.replace(temporary, data)
        save(marker, marker_payload)
        reply = {'local': True, 'digest': checksum, 'bytes': size}
        if versions is not None:
            reply['versions'] = versions
        return reply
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
