"""Admission evidence from an actual root user child, never from bootstrap."""
import ctypes
import errno
import json
import os
from pathlib import Path
import resource
import socket


FORK_PROBE_LIMIT = 64
# Enough to reach the volume's data blocks, small next to the 5 GiB admission volume.
STORAGE_PROBE_BYTES = 16 << 20


def process_limit_locked(soft, hard):
    # An unchanged limit would be allowed without the seccomp lock.
    if type(soft) is not int or type(hard) is not int or soft < 0 or hard < 0 or soft > hard:
        return False
    try:
        resource.setrlimit(resource.RLIMIT_NPROC, (soft, hard))
    except ValueError:
        # CPython translates EPERM from setrlimit to ValueError.
        return True
    except OSError as error:
        return error.errno == errno.EPERM
    return False


def write_status(path):
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    except OSError as error:
        return 'full' if error.errno in (errno.ENOSPC, errno.EDQUOT) else 'denied'
    else:
        os.close(fd)
        os.unlink(path)
        return 'writable'


def writable(path):
    return write_status(path) == 'writable'


def storage_probe(path, size=STORAGE_PROBE_BYTES):
    """Write, fsync and read back `size` bytes on the Task Layer volume (#1832)."""
    import hashlib
    written, read = hashlib.sha256(), hashlib.sha256()
    try:
        with open(path, 'xb') as target:
            for offset in range(0, size, 1 << 20):
                chunk = os.urandom(min(1 << 20, size - offset))
                written.update(chunk)
                target.write(chunk)
            target.flush()
            os.fsync(target.fileno())
        with open(path, 'rb') as source:
            while chunk := source.read(1 << 20):
                read.update(chunk)
    except OSError as error:
        return {'storage_bytes': size, 'storage_verified': False,
                'storage_error': errno.errorcode.get(error.errno, str(error))}
    finally:
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
    verified = written.digest() == read.digest()
    return {'storage_bytes': size, 'storage_verified': verified,
            'storage_error': None if verified else 'read-back mismatch'}


def fork_denied_within(target):
    # Prove the guest RLIMIT_NPROC ceiling by one bounded fork burst.
    if target <= 0 or target > FORK_PROBE_LIMIT:
        return False
    children = []
    read_end, write_end = os.pipe()
    try:
        for _ in range(target + 1):
            try:
                pid = os.fork()
            except OSError as error:
                return error.errno == errno.EAGAIN
            if pid == 0:
                os.close(write_end)
                try:
                    os.read(read_end, 1)
                finally:
                    os._exit(0)
            children.append(pid)
        return False
    finally:
        os.close(read_end)
        os.close(write_end)
        for pid in children:
            os.waitpid(pid, 0)


def probe(*, check_forks):
    fields = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)
    soft, hard = resource.getrlimit(resource.RLIMIT_NPROC)
    try:
        resource.setrlimit(resource.RLIMIT_NPROC, (soft, hard + 1))
        unraiseable = False
    except (ValueError, OSError):
        unraiseable = True
    try:
        raw = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)
        raw.close()
        raw_socket = True
    except OSError:
        raw_socket = False
    libc = ctypes.CDLL(None, use_errno=True)
    ctypes.set_errno(0)
    user_namespace_blocked = libc.unshare(0x10000000) == -1 and ctypes.get_errno() == errno.EPERM
    try:
        os.readlink('/proc/1/root')
        proc_root_blocked = False
    except OSError as error:
        proc_root_blocked = error.errno in (errno.EACCES, errno.EPERM)
    filename = '.aidash-admission-' + str(os.getpid())
    root_status = write_status('/' + filename)
    return {'uid': os.getuid(), 'kernel': os.uname().release,
            'no_new_privs': int(fields['NoNewPrivs']),
            'caps': {key: int(fields[key], 16) for key in ('CapInh', 'CapPrm', 'CapEff', 'CapBnd', 'CapAmb')},
            'process_limit': [soft, hard], 'process_limit_unraiseable': unraiseable,
            'process_limit_locked': process_limit_locked(soft, hard),
            'fork_denied': fork_denied_within(soft) if check_forks and soft <= FORK_PROBE_LIMIT else None,
            'raw_socket': raw_socket,
            'system_absent': not os.path.lexists('/scratch-system'),
            'user_namespace_blocked': user_namespace_blocked, 'proc_root_blocked': proc_root_blocked,
            'service_account_absent': not Path('/var/run/secrets/kubernetes.io/serviceaccount/token').exists(),
            'root_writable': root_status == 'writable', 'root_full': root_status == 'full',
            'helpers_read_only': not writable('/.aidash-helpers/' + filename)}


if __name__ == '__main__':
    print(json.dumps(probe(check_forks=True), separators=(',', ':')))
