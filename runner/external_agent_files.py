"""File transfer protocol shared by the Runner and the fixed ACP Pod helper."""

from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
import unicodedata
import uuid


class Rejected(Exception):
    def __init__(self, code, message):
        self.code, self.message = code, message


def identity(value):
    parsed = str(uuid.UUID(value))
    if value != parsed:
        raise Rejected(400, "canonical UUID required")
    return parsed

CHUNK_BYTES = 4 << 20
WORK_BYTES = 1 << 30
MAX_FILES = 1024


def valid_path(path):
    if not isinstance(path, str) or '\\' in path:
        return False
    try:
        size = len(path.encode())
        return (size <= 1024 and all(p not in ('', '.', '..') and len(p.encode()) <= 255 for p in path.split('/'))
                and not any(unicodedata.category(c) == 'Cc' for c in path))
    except UnicodeError:
        return False


def manifest(files):
    if not isinstance(files, list) or len(files) > MAX_FILES:
        raise Rejected(400, 'invalid External Agent file manifest')
    seen, paths, total = set(), set(), 0
    for entry in files:
        if (not isinstance(entry, dict) or entry.keys() != {'id', 'path', 'size', 'digest'}
                or not isinstance(entry['id'], str) or not valid_path(entry['path'])
                or type(entry['size']) is not int or not 0 <= entry['size'] <= WORK_BYTES
                or not isinstance(entry['digest'], str) or not re.fullmatch('[0-9a-f]{64}', entry['digest'])):
            raise Rejected(400, 'invalid External Agent file')
        file_id = identity(entry['id'])
        path = entry['path']
        if file_id in seen or path in paths:
            raise Rejected(400, 'duplicate External Agent file')
        seen.add(file_id)
        paths.add(path)
        total += entry['size']
    for path in paths:
        components = path.split('/')
        if any('/'.join(components[:depth]) in paths for depth in range(1, len(components))):
            raise Rejected(400, 'External Agent paths overlap')
    if total > WORK_BYTES:
        raise Rejected(413, 'External Agent workspace byte limit')
    return total


def write_chunk(path, offset, data, size):
    if not 0 <= offset <= size or len(data) > CHUNK_BYTES or offset + len(data) > size:
        raise Rejected(400, 'invalid External Agent chunk range')
    path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
    with os.fdopen(os.open(path, os.O_RDWR | os.O_NOFOLLOW | os.O_CREAT, 0o600), 'r+b') as stream:
        current = os.fstat(stream.fileno()).st_size
        stream.seek(offset)
        if offset < current:
            if stream.read(len(data)) != data:
                raise Rejected(409, 'FILE_CHANGED')
        elif offset == current:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        else:
            raise Rejected(409, 'missing preceding External Agent chunk')
    return offset + len(data)


def verify(path, entry):
    with path.open('rb') as stream:
        if os.fstat(stream.fileno()).st_size != entry['size']:
            raise Rejected(409, 'External Agent file size mismatch')
        if hashlib.file_digest(stream, 'sha256').hexdigest() != entry['digest']:
            raise Rejected(409, 'External Agent file digest mismatch')


@contextmanager
def workspace_file(root, path, create=False):
    if not valid_path(path):
        raise ValueError('invalid External Agent workspace path')
    parent = os.open(root, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        folders = path.split('/')
        for directory in folders[:-1]:
            if create:
                try:
                    os.mkdir(directory, mode=0o700, dir_fd=parent)
                except FileExistsError:
                    pass
            child = os.open(directory, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
        flags = os.O_NOFOLLOW | os.O_NONBLOCK
        flags |= os.O_WRONLY | os.O_CREAT | os.O_EXCL if create else os.O_RDONLY
        fd = os.open(folders[-1], flags, mode=0o600, dir_fd=parent)
        with os.fdopen(fd, 'wb' if create else 'rb') as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                raise ValueError('External Agent workspace entry is not a regular file')
            yield stream
    finally:
        os.close(parent)


def copy_exact(source, destination, size):
    if not 0 <= size <= WORK_BYTES:
        raise ValueError('invalid External Agent file size')
    remaining = size
    checksum = hashlib.sha256()
    while remaining:
        block = source.read(min(remaining, 1 << 20))
        if not block:
            raise ValueError('External Agent file ended early')
        destination.write(block)
        checksum.update(block)
        remaining -= len(block)
    return checksum.hexdigest()


def workspace_manifest(root):
    files = []
    total = 0
    for directory, folders, names in os.walk(root, followlinks=False):
        folders.sort()
        for name in sorted(names):
            path = (Path(directory) / name).relative_to(root).as_posix()
            candidate = root / path
            if not stat.S_ISREG(candidate.lstat().st_mode):
                continue
            with workspace_file(root, path) as stream:
                size = os.fstat(stream.fileno()).st_size
                total += size
                if len(files) >= MAX_FILES or total > WORK_BYTES:
                    raise ValueError('External Agent workspace exceeds the collection limit')
                checksum = hashlib.file_digest(stream, 'sha256').hexdigest()
            files.append({'id': str(uuid.uuid5(uuid.NAMESPACE_URL, path)), 'path': path,
                          'size': size, 'digest': checksum})
    return files


def main():
    root = Path('/work')
    action, *args = sys.argv[1:]
    if action == 'manifest' and not args:
        print(json.dumps(workspace_manifest(root), separators=(',', ':'), ensure_ascii=False))
        return
    path, size, expected = args
    size = int(size)
    if action == 'stage':
        with workspace_file(root, path, create=True) as destination:
            checksum = copy_exact(sys.stdin.buffer, destination, size)
            if checksum != expected or sys.stdin.buffer.read(1):
                raise ValueError('External Agent input changed')
    elif action == 'fetch':
        with workspace_file(root, path) as source:
            checksum = copy_exact(source, sys.stdout.buffer, size)
            if checksum != expected or source.read(1):
                raise ValueError('External Agent artifact changed')
    else:
        raise ValueError('unknown External Agent file operation')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, Rejected):
        sys.exit('External Agent file transfer failed')
