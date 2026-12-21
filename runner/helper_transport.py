"""Frame a controller-owned helper program ahead of its existing stdin."""
from functools import lru_cache
import json
from pathlib import Path
import zlib

ROOT = Path(__file__).resolve().parent
MODULES = ('sandbox_v2', 'system_changes', 'execution_pod', 'pod_base', 'helper_protocol',
           'files_v2', 'user_probe', 'network_probe', 'runner_log', 'fold_scope')


@lru_cache(maxsize=1)
def bundle_frame():
    data = zlib.compress(json.dumps({
        module: (ROOT / (module + '.py')).read_text(encoding='utf-8')
        for module in MODULES
    }, separators=(',', ':')).encode())
    return b'AIDASH-HELPER/1 %d\n' % len(data) + data


def prepare_helper_exec(arguments):
    if not arguments or arguments[0] != 'exec' or '--' not in arguments:
        return arguments, b''
    separator = arguments.index('--')
    command = arguments[separator + 1:]
    if len(command) < 6 or command[5] != '/.aidash-helpers/sandbox_v2.py':
        return arguments, b''
    prefix = arguments[:separator]
    if '-i' not in prefix:
        prefix.insert(1, '-i')
    # Passing this small launcher inline also works with the previous base,
    # whose read-only mount predates the streaming protocol.
    fallback = (ROOT / 'helper_launcher.py').read_text(encoding='utf-8')
    launcher = (
        "from pathlib import Path; p = Path('/.aidash-helpers/helper_launcher.py'); "
        f"exec(compile(p.read_bytes() if p.is_file() else {fallback!r}, str(p), 'exec'))"
    )
    return [*prefix, '--', *command[:5], '-c', launcher, *command[6:]], bundle_frame()


def dispatch(arguments, read_pod):
    """Resolve execution ABI from the target, including after a Runner restart."""
    from execution_pod import helper_command, base_command
    from helper_protocol import BINARY, rust_pod

    if arguments[:1] != ['exec'] or '--' not in arguments:
        return arguments, b''
    split = arguments.index('--') + 1
    prefix, command = arguments[:split], arguments[split:]
    if prefix[-3:] != ['-c', 'execution', '--']:
        return arguments, b''
    for launcher in (helper_command(), base_command()):
        if command[:len(launcher)] != launcher:
            continue
        operation, *args = command[len(launcher):]
        if operation == 'fenced-exec':
            break
        if rust_pod(read_pod(['get', 'pod', prefix[-4], '-o', 'json'])):
            entry = {'chroot': 'guest-exec', 'checkpoint-layer': 'checkpoint'}.get(operation, operation)
            return [*prefix, BINARY, entry, *args], b''
        break
    return prepare_helper_exec(arguments)
