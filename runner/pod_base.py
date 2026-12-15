"""Stable Execution Pod startup and privilege reduction."""
import ctypes
import os

# Linux capability numbers; Docker requires these, normal commands must never
# regain them even through setuid binaries or file capabilities.
_IDENTITY_CAPS = (6, 7, 24)  # SETGID, SETUID, SYS_RESOURCE
_BLOCKED = (12, 13, 18, 21)  # NET_ADMIN, NET_RAW, SYS_CHROOT, SYS_ADMIN
_PR_SET_DUMPABLE = 4
_PR_CAPBSET_DROP = 24
_PR_SET_NO_NEW_PRIVS = 38
_PR_CAP_AMBIENT = 47
_PR_CAP_AMBIENT_CLEAR_ALL = 4
_CAP_VERSION_3 = 0x20080522
SCRATCH_ROOT = '/scratch-system/scratch'


class _Header(ctypes.Structure):
    _fields_ = [('version', ctypes.c_uint32), ('pid', ctypes.c_int)]


class _Data(ctypes.Structure):
    _fields_ = [('effective', ctypes.c_uint32), ('permitted', ctypes.c_uint32),
                ('inheritable', ctypes.c_uint32)]



def drop_user_capabilities(docker_enabled):
    """Permanently reduce this process only; call after forking bootstrap."""
    if type(docker_enabled) is not bool:
        raise ValueError('docker_enabled must be a boolean')
    libc = ctypes.CDLL(None, use_errno=True)

    def check(result):
        if result != 0:
            code = ctypes.get_errno()
            raise OSError(code, os.strerror(code))

    blocked = _IDENTITY_CAPS if docker_enabled else _IDENTITY_CAPS + _BLOCKED
    # Removing a capability from the bounding set requires CAP_SETPCAP,
    # which must still be effective while this loop executes.
    for capability in blocked:
        check(libc.prctl(_PR_CAPBSET_DROP, capability, 0, 0, 0))
    header, data = _Header(_CAP_VERSION_3, 0), (_Data * 2)()
    check(libc.capget(ctypes.byref(header), ctypes.byref(data)))
    for capability in blocked:
        item, bit = data[capability // 32], 1 << (capability % 32)
        item.effective &= ~bit
        item.permitted &= ~bit
        item.inheritable &= ~bit
    check(libc.capset(ctypes.byref(header), ctypes.byref(data)))
    check(libc.prctl(_PR_CAP_AMBIENT, _PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0))
    check(libc.prctl(_PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))


def validate_system_root(root):
    """Reject attacker-controlled links in the privileged chroot path."""
    import stat
    root = os.path.abspath(root)
    if root == '/' or os.path.realpath(root) == '/':
        raise ValueError('system root cannot be the container root')
    for path in (os.path.dirname(root), root):
        if not stat.S_ISDIR(os.lstat(path).st_mode):
            raise ValueError('system root must be a directory without symlinks')


def guest_process_limit():
    # Pods admitted before derived limits carry their ceiling in the immutable spec.
    value = os.environ.get('AIDASH_PROCESS_LIMIT')
    if value is None:
        with open('/.aidash-helpers/.guard-ready', encoding='ascii') as receipt:
            value = receipt.read(32)
    if not value.isascii() or not value.isdecimal() or not 0 < int(value) <= 2**31 - 1:
        raise ValueError('invalid guest process ceiling')
    return int(value)


def lock_process_limit():
    """Deny writes to RLIMIT_NPROC while allowing reads and other resource limits."""
    import errno
    import resource

    class Comparison(ctypes.Structure):
        _fields_ = [('argument', ctypes.c_uint), ('operation', ctypes.c_uint),
                    ('value', ctypes.c_uint64), ('mask', ctypes.c_uint64)]

    lib = ctypes.CDLL('libseccomp.so.2')
    lib.seccomp_init.argtypes = [ctypes.c_uint32]
    lib.seccomp_init.restype = ctypes.c_void_p
    lib.seccomp_release.argtypes = [ctypes.c_void_p]
    lib.seccomp_release.restype = None
    lib.seccomp_load.argtypes = [ctypes.c_void_p]
    lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    lib.seccomp_rule_add_array.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int,
                                          ctypes.c_uint, ctypes.POINTER(Comparison)]
    context = lib.seccomp_init(0x7fff0000)  # SCMP_ACT_ALLOW
    if not context:
        raise MemoryError('seccomp_init')
    try:
        equal, unequal = 4, 1
        rules = [(b'setrlimit', [Comparison(0, equal, resource.RLIMIT_NPROC, 0)]),
                 (b'prlimit64', [Comparison(1, equal, resource.RLIMIT_NPROC, 0),
                                 Comparison(2, unequal, 0, 0)])]
        for name, arguments in rules:
            number = lib.seccomp_syscall_resolve_name(name)
            if number < 0 and name == b'setrlimit':
                continue  # Some architectures only expose prlimit64.
            if number < 0:
                raise RuntimeError('missing prlimit64 syscall')
            result = lib.seccomp_rule_add_array(context, 0x50000 | errno.EPERM, number,
                                                len(arguments), (Comparison * len(arguments))(*arguments))
            if result < 0:
                raise OSError(-result, os.strerror(-result))
        result = lib.seccomp_load(context)
        if result < 0:
            raise OSError(-result, os.strerror(-result))
    finally:
        lib.seccomp_release(context)


def enter_user_root(root, cwd, docker_enabled, *, probe_ceiling=None):
    if not isinstance(cwd, str):
        raise ValueError('cwd is required')
    if cwd.startswith('/') or '..' in cwd.split('/'):
        raise ValueError('cwd must be relative to /work')
    validate_system_root(root)
    import resource
    process_limit = guest_process_limit()
    if probe_ceiling is not None:
        process_limit = min(process_limit, probe_ceiling)
    # A root without CAP_SYS_RESOURCE cannot raise the container's hard ceiling;
    # the probe uses the ceiling the Pod actually has.
    _, hard = resource.getrlimit(resource.RLIMIT_NPROC)
    if hard != resource.RLIM_INFINITY:
        process_limit = min(process_limit, hard)
    resource.setrlimit(resource.RLIMIT_NPROC, (process_limit, process_limit))
    lock_process_limit()
    os.chroot(root)
    enter_working_directory('/work', cwd)
    drop_user_capabilities(docker_enabled)
    if 'AIDASH_POD_PLACEMENT' in os.environ:
        os.environ.update(package_environment())


def enter_working_directory(root, cwd):
    """Create Aidash's working folders without following replaced directory links."""
    import uuid

    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    parts = cwd.split('/')
    task_directory = False
    if len(parts) == 2 and parts[0] in ('threads', 'duties'):
        try:
            task_directory = str(uuid.UUID(parts[1])) == parts[1]
        except ValueError:
            pass

    directory = os.open(root, flags)
    try:
        try:
            os.mkdir('shared', dir_fd=directory)
        except FileExistsError:
            pass
        if task_directory:
            for part in parts:
                try:
                    os.mkdir(part, dir_fd=directory)
                except FileExistsError:
                    pass
                child = os.open(part, flags, dir_fd=directory)
                os.close(directory)
                directory = child
            os.fchdir(directory)
        else:
            target = os.path.realpath(os.path.join(root, cwd))
            if os.path.commonpath([root, target]) != root:
                raise ValueError('cwd must resolve beneath /work')
            os.chdir(target)
    finally:
        os.close(directory)


def save_image_environment(store, environ):
    """Capture image-provided environment outside the guest filesystem."""
    import json
    import uuid
    from pathlib import Path
    store = Path(store)
    values = {key: value for key, value in environ.items()
              if not key.startswith(('AIDASH_', 'KUBERNETES_')) and key != 'HOSTNAME'}
    data = json.dumps(values, separators=(',', ':')).encode()
    if len(data) > 131072:
        raise ValueError('image environment exceeds the limit')
    temporary = store / ('environment.' + uuid.uuid4().hex + '.new')
    try:
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, 'wb') as file:
            file.write(data)
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, store / 'environment.json')
    finally:
        temporary.unlink(missing_ok=True)


def package_environment():
    root = '/var/cache/aidash-packages'
    return {'PIP_CACHE_DIR': root + '/pip', 'UV_CACHE_DIR': root + '/uv',
            'npm_config_cache': root + '/npm', 'YARN_CACHE_FOLDER': root + '/yarn',
            'npm_config_store_dir': root + '/pnpm', 'CARGO_HOME': '/var/lib/aidash-cargo',
            'GOMODCACHE': root + '/go-mod'}


def image_environment(root):
    import json
    fd = os.open(os.path.join(os.path.dirname(root), 'environment.json'), os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as file:
        data = file.read(131073)
    if len(data) > 131072:
        raise ValueError('image environment exceeds the limit')
    values = json.loads(data)
    if not isinstance(values, dict) or any(not isinstance(k, str) or not isinstance(v, str)
            or not k or '=' in k or '\x00' in k or '\x00' in v for k, v in values.items()):
        raise ValueError('invalid image environment')
    environment = {key: value for key, value in values.items()
                   if not key.startswith(('AIDASH_', 'KUBERNETES_')) and key not in
                   ('HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy', 'NODE_USE_ENV_PROXY')}
    for key in ('HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy', 'NO_PROXY', 'no_proxy'):
        if key in os.environ:
            environment[key] = os.environ[key]
    if 'HTTPS_PROXY' in os.environ:
        environment['NODE_USE_ENV_PROXY'] = '1'
    if 'AIDASH_POD_PLACEMENT' in os.environ:
        environment.update(package_environment())
    return environment


def chroot_command(root, cwd, argv, docker_enabled):
    """Enter the persistent system root and permanently reduce user authority."""
    if not argv:
        raise ValueError('command is required')
    validate_system_root(root)
    environment = image_environment(root)
    enter_user_root(root, cwd, docker_enabled)
    os.execvpe(argv[0], argv, environment)



def mount_rootfs(docker_enabled):
    """Bind runtime mounts into the persisted root before starting commands."""
    import stat

    root = '/scratch-system/image-root/rootfs'
    validate_system_root(root)
    libc = ctypes.CDLL(None, use_errno=True)
    runtime = root
    for component in ('run', 'aidash'):
        runtime = os.path.join(runtime, component)
        try:
            os.mkdir(runtime, 0o700)
        except FileExistsError:
            pass
        if not stat.S_ISDIR(os.lstat(runtime).st_mode):
            raise ValueError('Python session directory must not be a symlink')
    # The Scratch Space appears at both /scratch and /work, so shell commands
    # and the file tools see the same files whichever path a model uses.
    mounts = [('/proc', 'proc'), ('/dev', 'dev'), ('/tmp', 'tmp'),
              (SCRATCH_ROOT, 'scratch'), (SCRATCH_ROOT, 'work'),
              ('/.aidash-helpers', '.aidash-helpers')]
    if docker_enabled:
        mounts.append(('/docker-storage', 'var/lib/docker'))
    for source, relative in mounts:
        target = root
        for component in relative.split('/'):
            target = os.path.join(target, component)
            try:
                os.mkdir(target, 0o755)
            except FileExistsError:
                pass
            if not stat.S_ISDIR(os.lstat(target).st_mode):
                raise ValueError('mount target must be a directory: ' + target)
        # A retried bootstrap keeps the mounts that already succeeded.
        if os.path.ismount(target):
            continue
        # /dev contains the nested devpts mount; a plain bind omits it.
        flags = 4096 | (16384 if source in ('/dev', '/proc') else 0)  # MS_BIND | MS_REC
        if libc.mount(os.fsencode(source), os.fsencode(target), None, flags, None) != 0:
            code = ctypes.get_errno()
            raise OSError(code, os.strerror(code), target)



OPERATION_DIRECTORY = '/scratch-system/operations'
OUTPUT_DIRECTORY = '/scratch-system/operation-output'
BOOTSTRAP_READY_PATH = '/scratch-system/operations/.bootstrap-ready'
BOOTSTRAP_TRACKER_PATH = '/scratch-system/change-tracker.json'


def bootstrap_ready():
    uid = os.environ.get('AIDASH_POD_UID', '')
    if not uid or len(uid.encode('utf-8')) > 256:
        return False
    try:
        fd = os.open(BOOTSTRAP_READY_PATH, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(fd, 'rb') as file:
            return file.read(257) == uid.encode('utf-8')
    except OSError:
        return False


def bootstrap():
    import resource
    import signal
    import time
    from pathlib import Path
    uid = os.environ.get('AIDASH_POD_UID', '')
    if not uid or len(uid.encode('utf-8')) > 256:
        raise ValueError('invalid Execution Pod UID')
    Path(BOOTSTRAP_READY_PATH).unlink(missing_ok=True)
    process_limit = guest_process_limit()
    _, hard = resource.getrlimit(resource.RLIMIT_NPROC)
    if hard != resource.RLIM_INFINITY:
        process_limit = min(process_limit, hard)
    resource.setrlimit(resource.RLIMIT_NPROC, (process_limit, process_limit))
    import shutil
    output = Path(OUTPUT_DIRECTORY)
    try:
        if output.is_symlink():
            output.unlink()
        elif output.exists():
            shutil.rmtree(output)
        output.mkdir(mode=0o700)
    except OSError:
        pass
    if 'AIDASH_POD_PLACEMENT' in os.environ:
        import json
        import runpy
        while not Path(TASK_BINDING).is_file():
            time.sleep(.1)
        layer = runpy.run_path('/.aidash-helpers/task_layer.py')
        binding = json.loads(Path(TASK_BINDING).read_bytes())
        layer['mount_task_layer'](Path('/scratch-system'), Path('/space-base'), Path('/task-image'),
                                  binding['base_manifest'], os.environ['AIDASH_IMAGE_ID'],
                                  binding.get('patch'),
                                  binding.get('inherited'))
        configure_guest_apt('/scratch-system/image-root/rootfs')
    for attempt in range(3):
        try:
            mount_rootfs(os.environ.get('AIDASH_DOCKER_ENABLED') == 'true')
            break
        except OSError:
            if attempt == 2:
                raise
            time.sleep(1)
    Path(BOOTSTRAP_TRACKER_PATH).unlink(missing_ok=True)
    fd = os.open(BOOTSTRAP_READY_PATH, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'wb') as file:
        file.write(uid.encode('utf-8'))
    if os.getpid() == 1:
        signal.signal(signal.SIGCHLD, signal.SIG_IGN)
        import sys
        import threading
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        from system_changes import serve
        threading.Thread(target=serve, args=(guest_process_limit(),), name='system-changes', daemon=True).start()
    while True:
        signal.pause()



TASK_BINDING = '/scratch-system/operations/.task-placement'


def claim_task(value):
    import json
    import tempfile
    from pathlib import Path
    identity = json.loads(os.environ['AIDASH_POD_PLACEMENT'])
    if any(value.get(k) != v for k, v in identity.items()) or not value.get('task_id') or not value.get('task_generation'):
        raise ValueError('Task placement does not match the Pod')
    path = Path(TASK_BINDING)
    with tempfile.NamedTemporaryFile(dir=path.parent) as tmp:
        tmp.write(json.dumps(value).encode())
        tmp.flush()
        try:
            os.link(tmp.name, path)
        except FileExistsError:
            if json.loads(path.read_bytes()) != value:
                raise ValueError('Task Pod already belongs to a different generation') from None


def configure_guest_apt(root):
    """Install the sandbox-user setting without following guest-controlled links."""
    import uuid
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    directory = os.open(root, flags)
    try:
        for part in ('etc', 'apt', 'apt.conf.d'):
            try:
                child = os.open(part, flags, dir_fd=directory)
            except FileNotFoundError:
                return
            os.close(directory)
            directory = child
        temporary = '.aidash-' + uuid.uuid4().hex
        fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644, dir_fd=directory)
        try:
            with os.fdopen(fd, 'wb') as config:
                config.write(b'APT::Sandbox::User "root";\n')
            os.replace(temporary, '99-aidash-sandbox', src_dir_fd=directory, dst_dir_fd=directory)
        finally:
            try:
                os.unlink(temporary, dir_fd=directory)
            except FileNotFoundError:
                pass
    finally:
        os.close(directory)


def initialize_system_root(image_root, store, *, reset=False, image_identity=None, reset_request=None):
    """Copy image contents once, or replace them after the caller stops the Pod.

    The caller serializes startup and reset and must stop all user processes
    before reset. The scratch data directory is never touched.
    """
    import os
    from pathlib import Path
    import shutil
    import uuid

    image_root, store = Path(image_root), Path(store)
    store.mkdir(mode=0o700, parents=True, exist_ok=True)
    root, backup = store / 'rootfs', store / 'rootfs.previous'
    for stale in store.glob('rootfs.*.new'):
        if stale.is_symlink() or not stale.is_dir():
            stale.unlink()
        else:
            shutil.rmtree(stale)
    if root.is_symlink() or backup.is_symlink():
        raise ValueError('system root must not be a symlink')
    if not root.exists() and backup.exists():
        os.replace(backup, root)
    if reset and reset_request and root.exists():
        import json
        try:
            previous = json.loads((store / 'image-identity.json').read_bytes())
        except (ValueError, FileNotFoundError):
            previous = {}
        if previous.get('reset_request') == reset_request:
            reset = False
    if root.exists() and not reset:
        configure_guest_apt(root)
        return False
    # Never leave an old identity attached to a root that may be replaced.
    (store / 'image-identity.json').unlink(missing_ok=True)
    directory = os.open(store, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
    if reset:
        if root.exists():
            shutil.rmtree(root)
        if backup.exists():
            shutil.rmtree(backup)
    staging = store / ('rootfs.' + uuid.uuid4().hex + '.new')
    excluded = {'scratch', 'work', 'scratch-system', 'scratch-image', 'proc', 'sys', 'dev', 'tmp', '.aidash-helpers'}
    copied_links = {}

    def copy_image_file(source, target):
        info = os.stat(source, follow_symlinks=False)
        identity = (info.st_dev, info.st_ino)
        if info.st_nlink > 1 and identity in copied_links:
            os.link(copied_links[identity], target)
            return target
        result = shutil.copy2(source, target, follow_symlinks=False)
        if info.st_nlink > 1:
            copied_links[identity] = target
        return result

    try:
        shutil.copytree(image_root, staging, symlinks=True,
                        copy_function=copy_image_file,
                        ignore=lambda directory, names: excluded.intersection(names)
                        if Path(directory) == image_root else set())
        # copytree preserves modes and timestamps, but does not preserve owner.
        # Apply ownership without following image symlinks, then restore mode
        # bits that chown can clear (notably setuid/setgid).
        for directory, dirs, files in os.walk(staging, followlinks=False):
            for target in [Path(directory)] + [Path(directory) / name for name in dirs + files]:
                source = image_root / target.relative_to(staging)
                info = source.lstat()
                os.chown(target, info.st_uid, info.st_gid, follow_symlinks=False)
                shutil.copystat(source, target, follow_symlinks=False)
        configure_guest_apt(staging)
        for name in ('scratch', 'work', 'proc', 'sys', 'dev', 'tmp'):
            (staging / name).mkdir(exist_ok=True)
        if backup.exists():
            shutil.rmtree(backup)
        if root.exists():
            os.replace(root, backup)
        try:
            os.replace(staging, root)
        except OSError:
            if backup.exists() and not root.exists():
                os.replace(backup, root)
            raise
        if backup.exists():
            shutil.rmtree(backup)
        if image_identity is not None:
            import json
            marker_tmp = store / ('image-identity.' + uuid.uuid4().hex + '.new')
            try:
                with marker_tmp.open('x', encoding='utf-8') as file:
                    json.dump(dict(image=image_identity, **({'reset_request': reset_request} if reset_request else {})), file)
                    file.flush()
                    os.fsync(file.fileno())
                os.replace(marker_tmp, store / 'image-identity.json')
                directory = os.open(store, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    os.fsync(directory)
                finally:
                    os.close(directory)
            finally:
                marker_tmp.unlink(missing_ok=True)
    finally:
        if staging.exists():
            shutil.rmtree(staging)
    return True


if __name__ == '__main__':
    import sys
    from pathlib import Path
    if sys.argv[1:] == ['bootstrap']:
        bootstrap()
    elif sys.argv[1:] == ['ready']:
        raise SystemExit(0 if bootstrap_ready() else 1)
    elif sys.argv[1:] == ['checkpoint-layer']:
        import runpy
        runpy.run_path('/.aidash-helpers/layer_checkpoint.py', run_name='__main__')
    elif len(sys.argv) == 3 and sys.argv[1] == 'claim-task':
        import json
        claim_task(json.loads(sys.argv[2]))
    elif len(sys.argv) >= 5 and sys.argv[1] == 'fenced-exec':
        import json
        import time
        if time.time() >= int(sys.argv[3]) or json.loads(sys.argv[2]) != json.loads(Path(TASK_BINDING).read_bytes()):
            raise SystemExit('stale Task Pod generation')
        os.execvp(sys.argv[4], sys.argv[4:])
    elif sys.argv[1:] == ['image-environment']:
        save_image_environment('/run/aidash-image', os.environ)
    elif len(sys.argv) >= 6 and sys.argv[1] == 'chroot' and sys.argv[2] in ('docker', 'normal'):
        chroot_command(sys.argv[3], sys.argv[4], sys.argv[5:], sys.argv[2] == 'docker')
    else:
        raise SystemExit('invalid Pod base operation')
