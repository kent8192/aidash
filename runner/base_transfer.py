"""Transfer immutable Space Base blobs to the guard of the scheduled node."""

import base64
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import threading

from node_cache import digest, manifest_files
from runner_journal import sync_directory


@contextmanager
def active_transfer(folder):
    while True:
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        try:
            fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
        except FileNotFoundError:
            continue
        try:
            fcntl.flock(fd, fcntl.LOCK_SH)
            # An expiration may have removed this directory while we waited.
            if os.fstat(fd).st_nlink == 0:
                continue
            os.utime(fd)
            yield
            return
        finally:
            os.close(fd)


def expire_transfers(root, older_than):
    for folder in root.glob('*'):
        try:
            fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
        except FileNotFoundError:
            continue
        try:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            if os.fstat(fd).st_mtime < older_than:
                shutil.rmtree(folder)
        finally:
            os.close(fd)


MAX_PATCH_BYTES = 16 << 20


class TransferError(Exception):
    def __init__(self, status, code, message):
        super().__init__(message)
        self.status = status
        self.code = code
        self.message = message


def blob_state(folder, checksum):
    """Return (offset, length) of a staged blob; length is None until a PATCH declares it."""
    target = folder / checksum
    try:
        size = target.stat().st_size
        return size, size
    except FileNotFoundError:
        pass
    try:
        offset = target.with_suffix('.partial').stat().st_size
    except FileNotFoundError:
        offset = 0
    try:
        length = int(target.with_suffix('.length').read_text())
    except (FileNotFoundError, ValueError):
        length = None
    return offset, length


def receive_blob(folder, checksum, offset, length, body):
    """Append one tus PATCH body; return the new offset."""
    with active_transfer(folder):
        target = folder / checksum
        with target.with_suffix('.lock').open('ab') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            return append_blob(folder, target, checksum, offset, length, body)


def append_blob(folder, target, checksum, offset, length, body):
    current, stored = blob_state(folder, checksum)
    if target.is_file():
        if offset != current:
            raise TransferError(409, 'offset_mismatch', 'Space Base blob offset mismatch')
        return current
    if stored is not None and length is not None and length != stored:
        raise TransferError(400, 'invalid_request', 'Upload-Length differs from the declared length')
    length = stored if stored is not None else length
    if offset != current:
        raise TransferError(409, 'offset_mismatch', 'Space Base blob offset mismatch')
    new_offset = current + len(body)
    if length is not None and new_offset > length:
        raise TransferError(400, 'invalid_request', 'Space Base blob exceeds Upload-Length')
    sidecar = target.with_suffix('.length')
    if stored is None and length is not None:
        pending = sidecar.with_suffix('.length.tmp')
        pending.write_text(str(length))
        os.replace(pending, sidecar)
    partial = target.with_suffix('.partial')
    with partial.open('ab') as out:
        out.write(body)
        out.flush()
        os.fsync(out.fileno())
    if length is None or new_offset < length:
        return new_offset
    sha = hashlib.sha256()
    with partial.open('rb') as source:
        while chunk := source.read(1 << 20):
            sha.update(chunk)
    if sha.hexdigest() != checksum:
        partial.unlink()
        sidecar.unlink(missing_ok=True)
        raise TransferError(460, 'checksum_mismatch', 'staged blob digest mismatch')
    os.replace(partial, target)
    sidecar.unlink(missing_ok=True)
    sync_directory(folder)
    return length


def receive(folder, route, request):
    with active_transfer(folder):
        return receive_chunk(folder, route, request)


def receive_chunk(folder, route, request):
    """A retry may restart a transfer or repeat the last accepted chunk."""
    checksum = digest(request['digest'])
    target = folder / checksum
    with target.with_suffix('.lock').open('ab') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return append_chunk(folder, target, checksum, request)


def append_chunk(folder, target, checksum, request):
    if target.is_file():
        return target.is_file()
    offset = request['offset']
    data = base64.b64decode(request['data'], validate=True)
    if type(offset) is not int or offset < 0 or len(data) > 1 << 20:
        raise ValueError('invalid Space Base chunk')
    partial = target.with_suffix('.partial')
    with partial.open('a+b') as out:
        size = out.tell()
        if offset > size:
            raise ValueError('missing Space Base chunk')
        overlap = min(len(data), size - offset)
        out.seek(offset)
        if out.read(overlap) != data[:overlap]:
            raise ValueError('conflicting Space Base chunk')
        out.write(data[overlap:])
        if request['complete'] is True:
            if data or size != offset:
                raise ValueError('invalid final Space Base chunk')
            out.seek(0)
            sha = hashlib.sha256()
            while chunk := out.read(1 << 20):
                sha.update(chunk)
            if sha.hexdigest() != checksum:
                partial.unlink()
                raise ValueError('staged blob digest mismatch')
            os.fsync(out.fileno())
            os.replace(partial, target)
            sync_directory(folder)
    return True


def materialize(backend, guard, request, folder):
    with active_transfer(folder):
        send_version(backend, guard, request, folder)


def send_version(backend, guard, request, folder):
    version = request['version']
    manifest = (folder / version).read_bytes()
    files = manifest_files(manifest, version)
    header = dict(request, manifest_bytes=len(manifest))
    command = guard + ['space']
    with subprocess.Popen(command, stdin=subprocess.PIPE, env=backend.environment) as process:
        timer = threading.Timer(1800, process.kill)
        timer.start()
        try:
            try:
                with process.stdin as stream:
                    stream.write(json.dumps(header).encode() + b'\n')
                    stream.write(manifest)
                    for checksum in files.values():
                        with (folder / checksum).open('rb') as source:
                            stream.write(os.fstat(source.fileno()).st_size.to_bytes(8, 'big'))
                            shutil.copyfileobj(source, stream, 1 << 20)
            except BrokenPipeError:
                # A guard that already has this version returns without reading the body.
                pass
            from task_pods import check_cache_exit

            check_cache_exit(process.wait())
        finally:
            timer.cancel()


@contextmanager
def next_blob(stream):
    size = stream.read(8)
    if len(size) != 8:
        raise ValueError('missing Space Base file length')

    class BoundedReader:
        remaining = int.from_bytes(size, 'big')

        def read(self, count):
            chunk = stream.read(min(count, self.remaining))
            if self.remaining and not chunk:
                raise ValueError('incomplete Space Base file')
            self.remaining -= len(chunk)
            return chunk

    yield BoundedReader()


def guard_command(prefix, legacy, action, environment, pod=None, container='guard'):
    """Select once per target. Never replay a failed mutation on the other adapter."""
    binary = os.environ.get('AIDASH_NODE_GUARD_BINARY')
    if pod is not None:
        command = next((item.get('command') for item in pod['spec'].get('containers', [])
                        if item['name'] == container), None)
        if command == ['/opt/aidash/aidash-node-guard', 'watch']:
            binary = command[0]
    if not binary and legacy and os.path.basename(legacy[0]) == 'aidash-node-guard':
        binary = legacy[0]
    if not binary:
        return prefix + legacy, False
    if not os.path.isabs(binary):
        raise RuntimeError('absolute node guard binary required')
    args = prefix + [binary]
    manifest = json.loads(subprocess.check_output(
        args + ['--capabilities'], input=b'', env=environment, timeout=15))
    if (not re.fullmatch(r'1\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)', manifest['protocol_version'])
            or manifest['guard_generation'] != 1 or manifest['evidence_schema_version'] != 1
            or action not in manifest['capabilities']
            or (action != 'node-cache' and action not in manifest['supported_actions'])):
        raise RuntimeError('incompatible node guard capabilities')
    return args + (['node-cache'] if action == 'node-cache' else []), True
