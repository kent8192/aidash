"""Trusted, node-local gVisor lifecycle adapter. Never executes submitted code.

Only the dedicated runner may invoke this executable. It requires host runtime
control and is deliberately NOT mounted in or reachable from a sandbox. Inputs
name an observed execution container/pod UUID, never an arbitrary host path.
"""
from fractions import Fraction
import base64
import fcntl
import json
import os
from pathlib import Path
import re
import select
import signal
import stat
import subprocess
import sys
import threading
import time
import uuid

ROOT = Path(os.environ.get('AIDASH_GUARD_STATE', '/var/lib/aidash-node-guard'))
LEGACY_ROOT = Path(os.environ['AIDASH_GUARD_LEGACY_STATE']) if os.environ.get('AIDASH_GUARD_LEGACY_STATE') else None
MIGRATION_WARNED = set()
# Terminal tombstones this guard already adopted, by path and file identity.
# The shared legacy copy stays for other releases; an unchanged one is skipped
# so watch() does not reread and relock every historical tombstone each scan.
ADOPTED_TOMBSTONES = {}
RUNTIME = os.environ.get('AIDASH_RUNSC_ROOT', '/run/containerd/runsc/k8s.io')
RUNSC_BINARY = os.environ.get('AIDASH_RUNSC_BINARY', '/usr/local/bin/runsc')
CTR_BINARY = os.environ.get('AIDASH_CTR_BINARY', '/usr/bin/ctr')
CGROUP_ROOT = Path(os.environ.get('AIDASH_CGROUP_ROOT', '/sys/fs/cgroup'))
KUBELET_PODS = Path('/var/lib/kubelet/pods')
MOUNTINFO = Path('/proc/self/mountinfo')
SENTRY_BINARIES = tuple(json.loads(os.environ.get('AIDASH_SENTRY_BINARIES',
    '["/usr/local/bin/runsc", "/usr/local/bin/gvisor-bin/gvisor_sentry"]')))
NAMESPACE = os.environ.get('AIDASH_SANDBOX_NAMESPACE', 'aidash-sandbox')


def command(*args, deadline=None):
    timeout = 15 if deadline is None else min(15, deadline - time.monotonic())
    if timeout <= 0:
        raise subprocess.TimeoutExpired(args, 15)
    return subprocess.check_output(args, stderr=subprocess.PIPE, timeout=timeout)



def save(path, data, owner=None):
    temporary = path.with_suffix('.pending')
    with temporary.open('wb') as file:
        os.chmod(file.fileno(), 0o600)
        if owner is not None:
            os.fchown(file.fileno(), owner, owner)
        file.write(json.dumps(data).encode())
        file.flush()
        os.fsync(file.fileno())
    os.replace(temporary, path)
    fd = os.open(path.parent, os.O_DIRECTORY)
    os.fsync(fd)
    os.close(fd)


def validate(request, *, deadline=None):
    cid = request['container_id']
    pod = str(uuid.UUID(request['pod_uid']))
    area = str(uuid.UUID(request['area_id']))
    if not re.fullmatch('[0-9a-f]{64}', cid) or type(request['epoch']) is not int or request['epoch'] < 1:
        raise ValueError('invalid execution identity')
    info = json.loads(command(CTR_BINARY, '-n', 'k8s.io', 'containers', 'info', cid, deadline=deadline))
    labels = info['Labels']
    state = json.loads(command(RUNSC_BINARY, '--root=' + RUNTIME, 'state', cid, deadline=deadline))
    if request.get('protocol') == 'aidash-runner/2':
        pod_name, container_name = request.get('pod_name'), request.get('container_name')
        if (not isinstance(pod_name, str) or not re.fullmatch('scratch-[0-9a-f]{48}', pod_name)
                or container_name not in ('helpers', 'execution')
                or area != str(uuid.UUID(hex=pod_name[8:40]))):
            raise ValueError('invalid scratch execution identity')
    else:
        pod_name, container_name = None, 'execution'
    if (info['ID'] != cid or state['id'] != cid
            or info['Runtime']['Name'] != 'io.containerd.runsc.v1'
            or labels.get('io.kubernetes.pod.namespace') != NAMESPACE
            or labels.get('io.kubernetes.pod.uid') != pod
            or labels.get('io.kubernetes.container.name') != container_name
            or (labels.get('io.kubernetes.pod.name') != pod_name if pod_name is not None
                else not labels.get('io.kubernetes.pod.name', '').startswith('operation-'))
            or state['annotations'].get('io.kubernetes.cri.image-name') != request['image']):
        raise ValueError('sandbox binding mismatch')
    return cid, pod, area, state


def volume(pod, name):
    if name not in ('work', 'temp', 'control-temp'):
        raise ValueError('invalid volume')
    # The Pod UID was checked against containerd, and every path component is
    # opened without following a symlink. Payload paths never reach this prefix.
    return Path('/var/lib/kubelet/pods') / pod / 'volumes/kubernetes.io~empty-dir' / name


def cell_result_path(pod, operation_id):
    operation = str(uuid.UUID(operation_id))
    return volume(pod, 'control-temp') / 'cells' / (operation + '.result')


def read_cell_result(pod, operation_id):
    with cell_result_path(pod, operation_id).open('rb') as file:
        data = file.read((24 << 20) + 1)
    if len(data) > 24 << 20:
        raise ValueError('result budget')
    return json.loads(data)


def cell_finished(pod, operation_id):
    try:
        result = read_cell_result(pod, operation_id)
    except (OSError, ValueError):
        return False
    return isinstance(result, dict) and result.get('status') in ('completed', 'failed')


def open_file(root, path):
    parts = path.split('/')
    if len(path.encode()) > 1024 or not parts or any(p in ('', '.', '..') for p in parts) or '\\' in path or any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in path):
        raise ValueError('invalid file path')
    fd = os.open(root, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for part in parts[:-1]:
            child = os.open(part, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
        result = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
        info = os.fstat(result)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            os.close(result)
            raise ValueError('unsafe file type')
        return os.fdopen(result, 'rb')
    finally:
        os.close(fd)


def kill_sandbox(state, expected_start=None):
    pid = state['pid']
    if not isinstance(pid, int) or pid <= 1:
        raise ValueError('invalid sandbox pid')
    # A pidfd avoids signalling a reused PID. Validate the expected runtime
    # executable after opening the descriptor and before delivering SIGKILL.
    fd = os.pidfd_open(pid)
    try:
        if expected_start is not None and process_identity(pid)[0] != expected_start:
            raise ValueError('sandbox process identity changed')
        executable = f'/proc/{pid}/exe'
        if not any(os.path.exists(p) and os.path.samefile(executable, p) for p in SENTRY_BINARIES):
            raise ValueError('sandbox process identity changed')
        signal.pidfd_send_signal(fd, signal.SIGKILL)
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        if not poll.poll(15000):
            raise RuntimeError('sandbox termination unconfirmed')
    finally:
        os.close(fd)


def process_identity(pid):
    # Linux starttime fences PID reuse; the comm field may itself contain ')'.
    fields = (Path('/proc') / str(pid) / 'stat').read_text().rsplit(')', 1)[1].split()
    return fields[19], fields[0]


def gone(record):
    if not record.get('sentry_start') or not record.get('sentry_pid'):
        return False
    try:
        started, status = process_identity(record['sentry_pid'])
        return started != record['sentry_start'] or status == 'Z'
    except FileNotFoundError:
        return True


def binding(request, state, **fields):
    value = {k:v for k,v in request.items() if k not in ('code', 'pid_counter', 'host_task_limit')}
    value.update(native_cleanup_root=RUNTIME, native_cleanup_namespace=NAMESPACE)
    if state.get('pid', 0) > 1:
        value.update(sentry_pid=state['pid'], sentry_start=process_identity(state['pid'])[0])
    value.update(fields)
    return value


def handoff_cleanup(path, record):
    # Physical stop remains useful even if this durable handoff must be retried.
    # A separate exact-container record survives replacement of the area's heap.
    if record.get('native_cleanup_queued') and record.get('native_cleanup_owner') == str(ROOT):
        return
    try:
        cid = record['container_id']
        if not re.fullmatch('[0-9a-f]{64}', cid) or not record.get('terminated'):
            raise ValueError('unproven native cleanup identity')
        pending = {key:record[key] for key in
                   ('container_id', 'pod_uid', 'area_id', 'epoch', 'image', 'terminated')}
        pending.update(native_cleanup_root=record.get('native_cleanup_root', RUNTIME),
                       native_cleanup_namespace=record.get('native_cleanup_namespace', NAMESPACE))
        for key in ('sentry_pid', 'sentry_start', 'protocol', 'pod_name', 'container_name'):
            if key in record:
                pending[key] = record[key]
        directory = ROOT / 'runtime-cleanup'
        directory.mkdir(mode=0o700, exist_ok=True)
        target = directory / (cid + '.json')
        if target.exists():
            saved = json.loads(target.read_bytes())
            if any(saved.get(key) != value for key, value in pending.items()):
                raise ValueError('native cleanup binding changed')
        else:
            save(target, pending)
        fd = os.open(ROOT, os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
        record['native_cleanup_queued'] = True
        record['native_cleanup_owner'] = str(ROOT)
        save(path, record)
    except (OSError, ValueError, KeyError, TypeError) as error:
        # Do not withdraw positive physical proof or disclose command contents.
        print(type(error).__name__ + ': native cleanup handoff pending', file=sys.stderr, flush=True)


def retry_cleanup(cursor):
    directory = ROOT / 'runtime-cleanup'
    paths = sorted(directory.glob('*.json'))
    if not paths:
        return ''
    path = next((path for path in paths if path.name > cursor), paths[0])
    # Failure rotates to the next container instead of starving later obligations.
    try:
        record = json.loads(path.read_bytes())
        if not isinstance(record, dict):
            raise ValueError('invalid native cleanup record')
        cid = record['container_id']
        area = str(uuid.UUID(record['area_id']))
        if (not re.fullmatch('[0-9a-f]{64}', cid) or path.name != cid + '.json'
                or not record.get('terminated')
                or record['native_cleanup_root'] != RUNTIME
                or record['native_cleanup_namespace'] != NAMESPACE):
            raise ValueError('native cleanup owner changed')
        with (ROOT / (cid + '.container.lock')).open('a') as execution_lock:
            try:
                fcntl.flock(execution_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return path.name
            # Match handle's lock order, but release the area lock before any
            # native call. A different live heap keeps its deadline independent.
            with (ROOT / (area + '.lock')).open('a') as area_lock:
                try:
                    fcntl.flock(area_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return path.name
                current_path = ROOT / (area + '.json')
                current = json.loads(current_path.read_bytes()) if current_path.exists() else None
                if current and current.get('container_id') == cid and (
                        not current.get('terminated') or any(current.get(key) != record[key] for key in
                        ('pod_uid', 'area_id', 'epoch', 'image'))):
                    raise ValueError('native cleanup execution changed')
            deadline = time.monotonic() + 15
            # JSON list silently skips failed state loads in the pinned runsc.
            # Quiet list enumerates IDs without loading; a failed command or
            # unreadable runtime directory must never become absence evidence.
            with os.scandir(RUNTIME) as entries:
                for _ in entries:
                    pass
            ids = command(RUNSC_BINARY, '--root=' + RUNTIME, 'list', '--quiet',
                          deadline=deadline).decode().splitlines()
            if len(ids) != len(set(ids)) or any(not re.fullmatch('[0-9a-f]{64}', value) for value in ids):
                raise ValueError('ambiguous native container inventory')
            if cid in ids:
                _, _, _, state = validate(record, deadline=deadline)
                if state['status'] != 'stopped':
                    if state.get('pid') != record.get('sentry_pid') or not record.get('sentry_start'):
                        raise ValueError('native cleanup sentry changed')
                    try:
                        started, status = process_identity(state['pid'])
                    except FileNotFoundError:
                        pass
                    else:
                        if started != record['sentry_start'] or status != 'Z':
                            raise ValueError('native cleanup requires the original stopped sentry')
                # Supported idempotent native teardown after positive physical
                # stop. This is not a provider timestamp or a CRI completion claim.
                command(RUNSC_BINARY, '--root=' + RUNTIME, 'delete', '--force', cid,
                        deadline=deadline)
            path.unlink()
            fd = os.open(directory, os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        # Keep the obligation for a later status/watch/restart, separately from
        # the area tombstone that still permits output recovery.
        if path.exists():
            try:
                pending = json.loads(path.read_bytes())
                if not isinstance(pending, dict):
                    raise ValueError('invalid native cleanup record')
                if pending.get('last_error') != type(error).__name__:
                    pending['last_error'] = type(error).__name__
                    save(path, pending)
                    print(type(error).__name__ + ': native runtime cleanup pending', file=sys.stderr, flush=True)
            except (OSError, ValueError):
                print('native runtime cleanup record unavailable', file=sys.stderr, flush=True)
    return path.name


def cleanup_loop():
    cursor = ''
    while True:
        try:
            cursor = retry_cleanup(cursor)
        except Exception as error:
            print(type(error).__name__ + ': native cleanup scan pending', file=sys.stderr, flush=True)
        time.sleep(.2)


def filesystem_capacity(size, page_size):
    """The physical tmpfs ceiling for the manifest's logical byte budget."""
    if type(size) is not int or size <= 0 or type(page_size) is not int or page_size <= 0:
        raise ValueError('positive filesystem byte budget and page size required')
    return ((size + page_size - 1) // page_size) * page_size


def _find_scratch_mount(pod_uid, volume_name=None):
    """Locate the single persistent volume directory for a Pod UID without following symlinks."""
    pod_uid = str(uuid.UUID(pod_uid))
    if volume_name is not None:
        if not isinstance(volume_name, str) or not re.fullmatch(r'[a-z0-9]([-a-z0-9.]*[a-z0-9])?', volume_name):
            raise ValueError('invalid persistent volume name')
    root = KUBELET_PODS / pod_uid / 'volumes'
    candidates = []
    for plugin in ('kubernetes.io~csi', 'kubernetes.io~local-volume',
                   'kubernetes.io~gce-pd', 'kubernetes.io~aws-ebs'):
        directory = root / plugin
        if not directory.exists():
            continue
        if directory.is_symlink() or not directory.is_dir():
            raise ValueError('unsafe persistent volume directory')
        for volume in directory.iterdir():
            if volume.is_symlink() or not volume.is_dir():
                raise ValueError('unsafe persistent volume entry')
            mount = volume / 'mount' if plugin == 'kubernetes.io~csi' else volume
            if mount.is_symlink() or not mount.is_dir():
                raise ValueError('unsafe persistent volume mount')
            candidates.append((volume.name, mount))
    if len(candidates) != 1:
        raise ValueError('exactly one persistent volume required')
    found_volume, mount = candidates[0]
    if volume_name is not None and found_volume != volume_name:
        raise ValueError('mounted persistent volume does not match bound claim')
    return found_volume, mount


def scratch_capacity(pod_uid, requested_bytes):
    """Prove the single Scratch PVC has a filesystem no larger than its budget."""
    if type(requested_bytes) is not int or requested_bytes <= 0:
        raise ValueError('positive Scratch Space capacity required')
    _, mount = _find_scratch_mount(pod_uid)
    fs = os.statvfs(mount)
    capacity = fs.f_blocks * fs.f_frsize
    if capacity <= 0 or capacity > requested_bytes:
        raise ValueError('Scratch Space filesystem capacity is not enforced')
    return capacity


def read_storage_usage(pod_uid, volume_name):
    """Read host-side statvfs usage of a Pod's verified mounted persistent volume."""
    if not volume_name:
        raise ValueError('bound persistent volume name required')
    found_volume, mount = _find_scratch_mount(pod_uid, volume_name=volume_name)
    if not MOUNTINFO.is_file():
        raise ValueError('mountinfo unavailable')
    mount_options = None
    target = str(mount)
    for line in MOUNTINFO.read_text().splitlines():
        parts = line.split()
        if len(parts) >= 6 and parts[4] == target:
            mount_options = parts[5].split(',')
    if mount_options is None:
        raise ValueError('persistent volume is not mounted')
    if 'rw' not in mount_options:
        raise ValueError('persistent volume is not mounted read-write')
    fs = os.statvfs(mount)
    capacity_bytes = fs.f_blocks * fs.f_frsize
    if capacity_bytes <= 0:
        raise ValueError('persistent volume filesystem capacity unavailable')
    used_bytes = max(0, (fs.f_blocks - fs.f_bfree) * fs.f_frsize)
    available_bytes = max(0, fs.f_bavail * fs.f_frsize)
    return {
        'volume_name': found_volume,
        'capacity_bytes': capacity_bytes,
        'used_bytes': used_bytes,
        'available_bytes': available_bytes,
        'sampled_at': time.time(),
    }


def sentry_cgroup(pid):
    group = Path('/proc') / str(pid) / 'cgroup'
    hierarchy = next(line[3:] for line in group.read_text().splitlines() if line.startswith('0::'))
    if '..' in Path(hierarchy).parts:
        raise ValueError('invalid Sentry cgroup path')
    return CGROUP_ROOT / hierarchy.lstrip('/')


def pod_cgroup(sentry, pod_uid):
    """The Sentry's pod-level ancestor, named after the Kubernetes Pod UID.

    systemd names use the UID with underscores (``pod<uid>.slice``); the cgroupfs
    driver keeps the dashes (``pod<uid>``).  The Sentry itself sits in the
    container scope one level below.  Never return an ancestor outside the
    configured cgroup root.
    """
    uid = str(uuid.UUID(pod_uid))
    systemd = 'pod' + uid.replace('-', '_') + '.slice'
    cgroupfs = 'pod' + uid
    for parent in (sentry, *sentry.parents):
        if not parent.is_relative_to(CGROUP_ROOT):
            break
        if parent.name.endswith(systemd) or parent.name == cgroupfs:
            return parent
    raise ValueError('execution pod cgroup not found')


def read_pod_usage(sentry, pod_uid):
    """Read the host-side memory and CPU counters of the Pod from its cgroup."""
    group = pod_cgroup(sentry, pod_uid)
    memory_current = int((group / 'memory.current').read_text().strip())
    peak = group / 'memory.peak'
    memory_peak = int(peak.read_text().strip()) if peak.exists() else memory_current
    maximum = (group / 'memory.max').read_text().strip()
    usage = None
    for line in (group / 'cpu.stat').read_text().splitlines():
        fields = line.split()
        if len(fields) == 2 and fields[0] == 'usage_usec':
            usage = int(fields[1])
            break
    if usage is None or memory_current < 0:
        raise ValueError('execution pod cgroup usage unavailable')
    return {
        'memory_current_bytes': memory_current,
        'memory_peak_bytes': memory_peak,
        'memory_limit_bytes': None if maximum == 'max' else int(maximum),
        'cpu_usage_usec': usage,
        # Informational: the Runner timestamps its own sample ring so a node
        # clock skew cannot reorder samples.
        'sampled_at': time.time(),
    }


def pid_counter(directory):
    """Read the local Sentry controller and its file identity together."""
    try:
        with (directory / 'pids.events').open() as events:
            identity = os.fstat(events.fileno())
            count = int(dict(line.split() for line in events)['max'])
            return [identity.st_dev, identity.st_ino], count
    except (OSError, KeyError, ValueError):
        return None


def sample_pid_rejections(path, record):
    baseline = record.get('pid_counter')
    if not baseline or record.get('terminated') or record.get('protocol') != 'aidash-runner/2':
        return
    directory = Path(baseline['directory'])
    if directory.is_absolute() or '..' in directory.parts:
        return
    counter = pid_counter(CGROUP_ROOT / directory)
    if not counter or counter[0] != baseline['identity'] or counter[1] <= baseline['count']:
        return
    # The command service can replace a binding between the sample and this lock.
    with (ROOT / (path.stem + '.lock')).open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = json.loads(path.read_bytes())
        if (current.get('terminated') or current.get('pid_counter') != baseline or
                any(current.get(k) != record.get(k) for k in ('pod_uid', 'container_id', 'epoch'))):
            return
        current['pid_counter'].update(count=counter[1], last_rejection=time.time())
        save(path, current)


def start_network_listener(nonce):
    """Open a short-lived TCP/UDP positive-control listener on the node."""
    if not isinstance(nonce, str) or not re.fullmatch('[0-9a-f]{32}', nonce):
        raise ValueError('invalid network probe nonce')
    receipt = ROOT / ('network-' + nonce + '.seen')
    if receipt.exists():
        raise ValueError('network probe nonce was already used')
    program = '''import pathlib,select,socket,sys,time
tcp=socket.socket();tcp.bind(("0.0.0.0",0));tcp.listen(8)
udp=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);udp.bind(("0.0.0.0",tcp.getsockname()[1]))
print(tcp.getsockname()[1],flush=True)
end=time.monotonic()+90
while time.monotonic()<end:
 for s in select.select([tcp,udp],[],[],1)[0]:
  if s is tcp: c,_=tcp.accept();c.close()
  else:
   data=udp.recvfrom(65535)[0];nonce=bytes.fromhex(sys.argv[1])
   if data==nonce: pathlib.Path(sys.argv[2]).touch()
   elif data==b"control"+nonce: pathlib.Path(sys.argv[2]+".control").touch()
'''
    process = subprocess.Popen(['/usr/bin/nsenter', '-t', '1', '-n', sys.executable, '-I', '-c', program,
                                nonce, str(receipt)],
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
    ready, _, _ = select.select([process.stdout], [], [], 10)
    if not ready:
        process.kill()
        process.wait()
        raise RuntimeError('node network listener did not start')
    try:
        port = int(process.stdout.readline().strip())
        if not 1 <= port <= 65535 or process.poll() is not None:
            raise ValueError('invalid node network listener')
        start, _ = process_identity(process.pid)
        return {'pid': process.pid, 'start': start, 'port': port, 'nonce': nonce}
    except Exception:
        if process.poll() is None:
            process.kill()
            process.wait()
        raise
    finally:
        process.stdout.close()


def stop_network_listener(listener):
    pid = listener['pid']
    if type(pid) is not int or pid <= 1:
        raise ValueError('invalid node listener identity')
    if not re.fullmatch('[0-9a-f]{32}', listener.get('nonce', '')):
        raise ValueError('invalid node listener nonce')
    try:
        fd = os.pidfd_open(pid)
    except ProcessLookupError:
        (ROOT / ('network-' + listener['nonce'] + '.seen')).unlink(missing_ok=True)
        (ROOT / ('network-' + listener['nonce'] + '.seen.control')).unlink(missing_ok=True)
        return
    try:
        start, _ = process_identity(pid)
        if start != listener['start']:
            raise ValueError('node listener identity changed')
        signal.pidfd_send_signal(fd, signal.SIGKILL)
    finally:
        os.close(fd)
    (ROOT / ('network-' + listener['nonce'] + '.seen')).unlink(missing_ok=True)
    (ROOT / ('network-' + listener['nonce'] + '.seen.control')).unlink(missing_ok=True)


def derived_task_limits(memory_bytes, allocatable_bytes, threads_max, pid_max):
    values = (memory_bytes, allocatable_bytes, threads_max, pid_max)
    if any(type(value) is not int or value <= 0 for value in values) or memory_bytes > allocatable_bytes:
        raise ValueError('invalid node or Pod resource capacity')
    host = 9 * min(threads_max, pid_max) * memory_bytes // (10 * allocatable_bytes)
    guest = (host - 64) // 3
    if guest < 1:
        raise ValueError('insufficient host tasks for an Execution Pod')
    return host, guest


def handle(request):
    # Serialize validation with the watchdog. Its exact-bound pidfd tombstone
    # proves termination even when runsc has already removed its state. Only
    # observation/export can use that proof; it can never resurrect a sandbox.
    area = str(uuid.UUID(request['area_id']))
    cid = request['container_id']
    if not re.fullmatch('[0-9a-f]{64}', cid):
        raise ValueError('invalid execution identity')
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (ROOT / (cid + '.container.lock')).open('a') as execution_lock, \
            (ROOT / (area + '.lock')).open('a') as lock:
        fcntl.flock(execution_lock, fcntl.LOCK_EX)
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = ROOT / (area + '.json')
        previous = json.loads(path.read_bytes()) if path.exists() else None
        bound = previous and all(
            previous.get(k) == request.get(k) for k in
            ('container_id', 'pod_uid', 'area_id', 'epoch', 'image'))
        if (bound and request.get('protocol') == 'aidash-runner/2' and request.get('action') == 'terminate'
                and previous.get('protocol') == 'aidash-runner/2'
                and previous.get('pod_name') == request.get('pod_name')
                and previous.get('sentry_pid') and previous.get('sentry_start')):
            stopped = previous.get('terminated') or gone(previous)
            last_rejection = (previous.get('pid_counter') or {}).get('last_rejection')
            if not previous.get('terminated') and stopped and last_rejection is not None:
                previous['host_task_limit'] = 0 <= time.time() - last_rejection <= 2
            if not stopped:
                kill_sandbox({'pid': previous['sentry_pid']}, expected_start=previous['sentry_start'])
            previous.update(terminated=True, deadline=None, frozen=False)
            save(path, previous)
            result = {'termination_confirmed': True}
            if previous.get('host_task_limit'):
                result['host_task_limit'] = True
            return result
        previous_stopped = previous and (previous.get('terminated') or gone(previous))
        if previous_stopped:
            if previous.get('container_id') == cid and not bound:
                raise ValueError('terminated execution cannot be reused')
            if not previous.get('terminated'):
                if previous.get('action') == 'cell' and previous.get('deadline') is not None and time.time() < previous['deadline']:
                    previous.update(cell_operation_id=previous.get('operation_id'), cell_deadline_expired=False)
                previous.update(terminated=True, deadline=None, frozen=False)
                save(path, previous)
            handoff_cleanup(path, previous)
            if not bound and (not previous.get('native_cleanup_queued')
                              or previous.get('native_cleanup_owner') != str(ROOT)):
                raise ValueError('previous native cleanup handoff is not durable')
        if bound and previous_stopped:
            if request['action'] in ('terminate', 'status', 'cell_status'):
                result = {'termination_confirmed': True, 'status': 'stopped'}
                if request.get('operation_id') == previous.get('cell_operation_id') and isinstance(previous.get('cell_deadline_expired'), bool):
                    result['deadline_expired'] = previous['cell_deadline_expired']
                return result
            if request['action'] not in ('export', 'read', 'logs'):
                raise ValueError('sandbox terminated; reset required')
            cid, pod, state = previous['container_id'], str(uuid.UUID(previous['pod_uid'])), {'status': 'stopped'}
        else:
            cid, pod, area, state = validate(request)
        transition = (previous and request.get('protocol') == 'aidash-runner/2'
                      and request.get('action') == 'v2_limits'
                      and previous.get('protocol') == 'aidash-runner/2'
                      and previous.get('pod_uid') == request.get('pod_uid')
                      and previous.get('pod_name') == request.get('pod_name')
                      and previous.get('epoch') == request.get('epoch')
                      and previous.get('sentry_pid') == state.get('pid')
                      and request.get('container_name') == 'execution')
        if (previous and not previous_stopped and not bound and not transition
                and previous.get('protocol') == 'aidash-runner/2'
                and request.get('protocol') == 'aidash-runner/2'):
            raise ValueError('stale binding: previous execution sentry is still live')
        if previous and (request['epoch'] < previous['epoch'] or
                         request['epoch'] == previous['epoch'] and previous['container_id'] != cid and not transition):
            raise ValueError('stale execution epoch')
        op = request['action']
        if op in ('v2_network_start', 'v2_network_reach', 'v2_network_udp_control',
                  'v2_network_seen', 'v2_network_stop'):
            if request.get('protocol') != 'aidash-runner/2' or not bound or not previous:
                raise ValueError('verified Execution Pod binding required')
            if previous.get('sentry_pid') != state.get('pid'):
                raise ValueError('sandbox identity changed')
            if op in ('v2_network_reach', 'v2_network_udp_control'):
                import ipaddress
                import socket
                address = ipaddress.IPv4Address(request['address'])
                expected_port = 18080 if op == 'v2_network_reach' else 18081
                if not address.is_private or address.is_loopback or address.is_link_local or request.get('port') != expected_port:
                    raise ValueError('invalid network canary target')
                if op == 'v2_network_udp_control':
                    listener = previous.get('network_listener')
                    if not listener:
                        raise ValueError('node network listener unavailable')
                    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
                        sock.sendto(b'control' + bytes.fromhex(listener['nonce']), (str(address), 18081))
                    return {'sent': True}
                try:
                    with socket.create_connection((str(address), 18080), timeout=2):
                        return {'reachable': True}
                except OSError:
                    return {'reachable': False}
            if op == 'v2_network_start':
                if previous.get('network_listener'):
                    raise ValueError('node network listener already active')
                listener = start_network_listener(request.get('nonce'))
                save(path, dict(previous, network_listener=listener))
                return {'port': listener['port']}
            listener = previous.get('network_listener')
            if op == 'v2_network_seen':
                if not listener:
                    raise ValueError('node network listener unavailable')
                receipt = ROOT / ('network-' + listener['nonce'] + '.seen')
                return {'seen': receipt.exists(), 'control_seen': Path(str(receipt) + '.control').exists()}
            if listener:
                stop_network_listener(listener)
                save(path, dict(previous, network_listener=None))
            return {'stopped': True}
        if op in ('limits', 'v2_limits'):
            if op == 'v2_limits' and request.get('protocol') != 'aidash-runner/2':
                raise ValueError('Execution Pod protocol required')
            root = CGROUP_ROOT
            current = sentry_cgroup(state['pid'])
            sandbox_group = current
            guest = None
            if op == 'v2_limits' and 'node_allocatable_bytes' in request:
                host_tasks, guest = derived_task_limits(
                    request['memory_bytes'], request['node_allocatable_bytes'],
                    int(Path('/proc/sys/kernel/threads-max').read_text()),
                    int(Path('/proc/sys/kernel/pid_max').read_text()))
                # A tighter ancestor bound still applies outside the Sentry.
                for parent in current.parents:
                    if not parent.is_relative_to(root):
                        break
                    maximum = parent / 'pids.max'
                    if maximum.exists():
                        limit = maximum.read_text().strip()
                        if limit != 'max':
                            host_tasks = min(host_tasks, int(limit))
                guest = (host_tasks - 64) // 3
                if guest < 1:
                    raise ValueError('insufficient host tasks for an Execution Pod')
            else:
                host_tasks = request['host_tasks']
            if type(host_tasks) is not int or host_tasks <= 0:
                raise ValueError('positive host task ceiling required')
            # The gVisor Sentry uses the Pod sandbox cgroup, which can retain
            # unlimited swap even when application containers have NoSwap.
            # Set this exact verified Sentry boundary before releasing code.
            (current / 'memory.swap.max').write_text('0')
            (current / 'pids.max').write_text(str(host_tasks))
            if (current / 'memory.swap.max').read_text().strip() != '0':
                raise ValueError('swap must be disabled at the Sentry boundary')
            if (current / 'pids.max').read_text().strip() != str(host_tasks):
                raise ValueError('host task ceiling must match at the Sentry boundary')
            cpus, memory, processes = [], [], []
            while current.is_relative_to(root):
                cpu = (current / 'cpu.max').read_text().split() if (current / 'cpu.max').exists() else ['max']
                if cpu[0] != 'max':
                    cpus.append(Fraction(int(cpu[0]), int(cpu[1])))
                for name, values in [('memory.max', memory), ('pids.max', processes)]:
                    if (current / name).exists():
                        value = (current / name).read_text().strip()
                        if value != 'max':
                            values.append(int(value))
                current = current.parent
            if not cpus or not memory or not processes:
                raise ValueError('cgroup v2 resource ceilings required')
            if op == 'v2_limits':
                actual_cpu = min(cpus)
                requested_millis = request.get('cpu_millis')
                if requested_millis is not None:
                    if type(requested_millis) is not int or requested_millis <= 0:
                        raise ValueError('invalid Execution Pod millicores')
                    expected_cpu = Fraction(requested_millis, 1000)
                else:
                    expected_cpu = Fraction(request['cpu'])
                observed = (actual_cpu, min(memory), min(processes))
                expected = (expected_cpu, request['memory_bytes'], host_tasks)
                result = {'cpu': float(observed[0]), 'memory_bytes': observed[1], 'host_tasks': observed[2]}
                if observed != expected:
                    raise ValueError('observed cgroup limits differ from execution profile: ' + str(result))
                result['scratch_capacity_bytes'] = scratch_capacity(pod, request['capacity_bytes'])
                if guest is not None:
                    result['guest_processes'] = guest
                result['swap_bytes'] = 0
                record = binding(request, state, frozen=False, deadline=None)
                counter = pid_counter(sandbox_group)
                if counter:
                    record['pid_counter'] = dict(directory=str(sandbox_group.relative_to(root)),
                                                 identity=counter[0], count=counter[1])
                    if (previous and previous.get('pod_uid') == pod
                            and (previous.get('pid_counter') or {}).get('identity') == counter[0]):
                        record['pid_counter'] = previous['pid_counter']
                save(path, record)
                return result
            disk = {}
            for name in ('work', 'temp'):
                fs = os.statvfs(volume(pod, name))
                disk[name] = fs.f_blocks * fs.f_frsize
            # The answer goes out as JSON, so the exact Fraction becomes a float here.
            result = {'cpu':float(min(cpus)), 'memory_bytes':min(memory), 'host_tasks':min(processes),
                      'working_bytes':disk['work'], 'temporary_bytes':disk['temp']}
            expected = {k: request[k] for k in result}
            page_size = os.sysconf('SC_PAGE_SIZE')
            for key in ('working_bytes', 'temporary_bytes'):
                expected[key] = filesystem_capacity(expected[key], page_size)
            if result != expected:
                raise ValueError('observed cgroup/filesystem limits differ from execution profile: ' + str(result))
            save(path, binding(request, state, frozen=False, deadline=None))
            result['swap_bytes'] = 0
            # The guest ceiling is enforced by the guest entry point's RLIMIT_NPROC,
            # independently checked by the immutable admission probe.
            result['processes'] = request['processes']
            return result
        if op == 'v2_usage':
            if request.get('protocol') != 'aidash-runner/2':
                raise ValueError('Execution Pod protocol required')
            return read_pod_usage(sentry_cgroup(state['pid']), pod)
        if op == 'v2_storage_usage':
            if request.get('protocol') != 'aidash-runner/2':
                raise ValueError('Execution Pod protocol required')
            if state.get('status') not in ('running', 'paused'):
                raise ValueError('live Execution Pod required')
            return read_storage_usage(pod, request.get('volume_name'))
        if op == 'status':
            return {'status': state['status'], 'termination_confirmed':state['status']=='stopped'}
        if op == 'freeze':
            if state['status'] == 'running':
                command(RUNSC_BINARY, '--root=' + RUNTIME, 'pause', cid)
            state = json.loads(command(RUNSC_BINARY, '--root=' + RUNTIME, 'state', cid))
            if state['status'] not in ('paused', 'stopped'):
                raise RuntimeError('writer freeze unconfirmed')
            save(path, binding(request, state, frozen=True, deadline=time.time()+min(request.get('idle_seconds',1800),1800)))
            return {'writer_frozen': state['status']=='paused', 'termination_confirmed': state['status']=='stopped', 'container_id': cid, 'pod_uid': pod}
        if op == 'terminate':
            stop_requested_at = time.time()
            if state['status'] in ('running', 'paused'):
                stopped = binding(request, state)
                kill_sandbox(state)
            elif state['status'] == 'stopped':
                stopped = dict(request, native_cleanup_root=RUNTIME, native_cleanup_namespace=NAMESPACE)
            else:
                raise ValueError('physical writer stop unconfirmed')
            if bound and previous.get('action') == 'cell' and previous.get('deadline') is not None:
                was_live = state['status'] in ('running', 'paused')
                after_deadline = stop_requested_at >= previous['deadline']
                if was_live or not after_deadline:
                    operation = previous['operation_id']
                    stopped.update(cell_operation_id=operation, cell_deadline_expired=(
                        was_live and after_deadline and not cell_finished(pod, operation)))
            stopped.update(frozen=False, terminated=True, deadline=None)
            save(path, stopped)
            handoff_cleanup(path, stopped)
            result = {'termination_confirmed': True}
            if request.get('operation_id') == stopped.get('cell_operation_id') and isinstance(stopped.get('cell_deadline_expired'), bool):
                result['deadline_expired'] = stopped['cell_deadline_expired']
            return result
        if op == 'cell':
            # Refuse admission without an independent deadline enforcer.
            with (ROOT / 'watch.lock').open('a') as watcher:
                try:
                    fcntl.flock(watcher, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise RuntimeError('node watchdog is unavailable')
            operation = str(uuid.UUID(request['operation_id']))
            if not isinstance(request['code'], str) or len(request['code'].encode()) > 65536:
                raise ValueError('code budget')
            seconds = request['seconds']
            if type(seconds) is not int or not 1 <= seconds <= 600:
                raise ValueError('time budget')
            control = volume(pod, 'control-temp')
            inputs = control / 'cells'
            inputs.mkdir(mode=0o700, exist_ok=True)
            os.chown(inputs, 10000, 10000)
            target = inputs / (operation + '.input')
            cell = {'operation_id': operation, 'code': request['code'], 'digest': request['digest']}
            if target.exists():
                if json.loads(target.read_bytes()) != cell:
                    raise ValueError('cell identity changed')
                # Recovery observes the recorded cell; it must not reset the
                # watchdog deadline or send it for execution a second time.
                return {'accepted': True}
            deadline = time.time() + seconds
            save(path, binding(request, state, frozen=False, deadline=deadline))
            save(target, cell, owner=10000)
            if state['status'] == 'paused':
                command(RUNSC_BINARY, '--root=' + RUNTIME, 'resume', cid)
            return {'accepted': True}
        if op == 'cell_status':
            if state['status'] == 'stopped':
                return {'status': 'stopped', 'termination_confirmed': True}
            try:
                return read_cell_result(pod, request['operation_id'])
            except FileNotFoundError:
                return {'status': 'running'}
        if op not in ('read', 'logs') or state['status'] not in ('paused', 'stopped'):
            raise ValueError('verified frozen writer required')
        if op == 'logs':
            root = volume(pod, 'control-temp')
            try:
                with open_file(root, 'output.bin') as file:
                    data = file.read(8 << 20)
            except FileNotFoundError:
                data = b''
            # Abrupt Sentry loss may drop in-flight output; never claim a
            # complete capture from a collector that could not finish draining.
            return {'stdout':base64.b64encode(data).decode(), 'truncated':True}
        root = volume(pod, 'work')
        offset = request['offset']
        if type(offset) is not int or offset < 0:
            raise ValueError('invalid offset')
        with open_file(root, request['path']) as file:
            file.seek(offset)
            data = file.read(4194304)
        return {'data': base64.b64encode(data).decode()}


def migrate_legacy():
    if LEGACY_ROOT is None or LEGACY_ROOT == ROOT or not LEGACY_ROOT.is_dir():
        return
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (LEGACY_ROOT / 'migration.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        for path in LEGACY_ROOT.glob('*.json'):
            try:
                stat = path.stat()
                identity = (stat.st_ino, stat.st_mtime_ns, stat.st_size)
                if ADOPTED_TOMBSTONES.get(path) == identity:
                    continue
                # Hold the same per-area lock as handle() so a live command cannot
                # write a newer record between the target check and adoption.
                with (ROOT / (path.stem + '.lock')).open('a') as area_lock:
                    fcntl.flock(area_lock, fcntl.LOCK_EX)
                    record = json.loads(path.read_bytes())
                    target = ROOT / path.name
                    if record.get('terminated') or gone(record):
                        # A terminal tombstone needs no live container: its removal is
                        # expected, and handle() relies on the tombstone to confirm
                        # termination and permit status/export/log recovery. It only
                        # matches an exact execution binding and never resurrects a
                        # sandbox, so it is copied rather than moved: without the
                        # container this shared directory cannot tell which release's
                        # namespace owned it, and each release keeps its own proof.
                        if not target.exists():
                            save(target, dict(record, terminated=True, deadline=None, frozen=False))
                        ADOPTED_TOMBSTONES[path] = identity
                    elif target.exists():
                        # A live command of this release already owns the area and
                        # its record is authoritative. Retire the legacy file without
                        # revalidating it, or every watch() scan would rerun the
                        # container checks. An exact copy was already migrated; a
                        # differing one is kept aside, outside the scanned *.json set.
                        if json.loads(target.read_bytes()) == record:
                            path.unlink()
                        else:
                            path.rename(path.with_suffix('.superseded'))
                            print('legacy guard state superseded by a live record', file=sys.stderr, flush=True)
                    else:
                        # validate checks the live container, Pod UID, image and this
                        # release's sandbox namespace before adopting an old deadline.
                        validate(record)
                        save(target, record)
                        path.unlink()
                MIGRATION_WARNED.discard(path)
            except Exception as error:
                if path not in MIGRATION_WARNED:
                    print(type(error).__name__ + ': legacy guard state not yet migrated', file=sys.stderr, flush=True)
                    MIGRATION_WARNED.add(path)


def cache_sweeper():
    # Filesystem accounting runs independently of the writer watchdog.
    while True:
        try:
            result = subprocess.run([sys.executable, '-I', str(Path(__file__).with_name('node_cache.py')), 'sweep'],
                                    timeout=300, check=False)
            if result.returncode not in (0, 75):
                print('Node cache sweep failed', file=sys.stderr, flush=True)
        except (OSError, subprocess.TimeoutExpired) as error:
            print('Node cache sweep: ' + str(error), file=sys.stderr, flush=True)
        time.sleep(30)


def watch():
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (ROOT / 'watch.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        # Slow native teardown cannot postpone physical writer deadline scans.
        # The existing watchdog owns this worker and its durable retry queue.
        threading.Thread(target=cleanup_loop, daemon=True).start()
        if os.environ.get('AIDASH_NODE_CACHE'):
            threading.Thread(target=cache_sweeper, daemon=True).start()
        while True:
            migrate_legacy()
            for path in ROOT.glob('*.json'):
                try:
                    record = json.loads(path.read_bytes())
                    sample_pid_rejections(path, record)
                    if record.get('terminated') and (not record.get('native_cleanup_queued')
                            or record.get('native_cleanup_owner') != str(ROOT)):
                        handle(dict(record, action='status'))
                    elif not record.get('terminated') and (gone(record) or
                            record.get('deadline') is not None and record['deadline'] <= time.time()):
                        handle(dict(record, action='terminate'))
                except Exception as error:
                    print(type(error).__name__ + ': watchdog could not confirm termination', file=sys.stderr, flush=True)
            time.sleep(.2)


if __name__ == '__main__':
    if sys.argv[1:] == ['watch']:
        watch()
    else:
        try:
            data = sys.stdin.buffer.read(131073)
            if len(data) > 131072:
                raise ValueError('control request budget')
            print(json.dumps(handle(json.loads(data))))
        except Exception as error:
            print(json.dumps({'error': str(error)[-500:]}))
            raise SystemExit(1) from None
