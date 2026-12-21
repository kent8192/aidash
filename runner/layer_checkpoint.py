"""Stream a Task Layer's upper directory to the trusted Runner journal at Stint end."""

import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import sys
import tarfile
import time
from uuid import UUID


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
