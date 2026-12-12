"""Warn a Task about new paths it wrote outside the Fold Scope (#1448).

The Fold Scope is `threads/<own thread>/`, `duties/<own duty>/`, `shared/` and the
Agent Plugin data directory, minus regenerable trees and ignored paths. A Task
cannot tell which other names will be dropped when its layer folds, so after each
foreground shell command the Runner lists only three places of the Task's own
overlay layer: the `/work` root, `/work/threads` and `/work/duties`. Names there
are checked without scanning any tree. Ignore rules live in the Thread folder
only, so they never apply at these places.
"""
from contextlib import contextmanager, suppress
import json
import os
import re
import stat

REGENERABLE = frozenset({'node_modules', 'target', '.venv', '__pycache__', 'dist', 'build', '.cache'})
# `.aidash` holds the Agent Plugin data directory (saved-plugin-data) and live plugin data.
IN_SCOPE_ROOT = frozenset({'threads', 'duties', 'shared', '.aidash'})
MAX_LINES = 10
MAX_NAMES = 4096
_CONTROL = re.compile(r'[\x00-\x1f\x7f]')


@contextmanager
def _directory(name, parent=None):
    fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def _names(directory):
    """Top-level names of one overlay upper directory, as `[name, is_directory]` pairs."""
    names = []
    try:
        with os.scandir(directory) as entries:
            for entry in entries:
                if len(names) >= MAX_NAMES:
                    break
                try:
                    mode = entry.stat(follow_symlinks=False).st_mode
                except OSError:
                    continue
                # An overlay whiteout is a 0/0 character device: a deletion, not a new path.
                if stat.S_ISCHR(mode):
                    continue
                names.append([entry.name, stat.S_ISDIR(mode)])
    except OSError:
        return []
    return sorted(names)


def listing(upper):
    """Pod side: the three places of the Task's own layer, names only."""
    found = {'root': [], 'threads': [], 'duties': []}
    with suppress(OSError), _directory(upper) as root, _directory('work', root) as work:
        found['root'] = _names(work)
        for name in ('threads', 'duties'):
            with suppress(OSError), _directory(name, work) as child:
                found[name] = _names(child)
    return found


def own_directory(cwd):
    """`('threads', id)` or `('duties', id)` from the Task's working directory, else None."""
    parts = cwd.split('/') if isinstance(cwd, str) else []
    if len(parts) >= 2 and parts[0] in ('threads', 'duties') and parts[1] not in ('', '.'):
        return parts[0], parts[1]
    return None


def _shown(path):
    return _CONTROL.sub('?', path)


def candidates(found, own):
    """Warnable paths in listing order: root, then threads, then duties."""
    kind, ident = own
    paths = []
    for name, is_dir in found.get('root', ()):
        if name not in IN_SCOPE_ROOT and name not in REGENERABLE:
            paths.append('/work/' + name + ('/' if is_dir else ''))
    # A Duty Task also folds its Thread, which the Runner cannot name from the working
    # directory, so only a Thread Task checks the other Threads.
    if kind == 'threads':
        for name, is_dir in found.get('threads', ()):
            if name != ident and name not in REGENERABLE:
                paths.append('/work/threads/' + name + ('/' if is_dir else ''))
    for name, is_dir in found.get('duties', ()):
        if (kind, name) != ('duties', ident) and name not in REGENERABLE:
            paths.append('/work/duties/' + name + ('/' if is_dir else ''))
    return paths


def notice(found, own, warned):
    """Lines to append to a command's output; records the named paths in `warned`."""
    if own is None or not isinstance(found, dict):
        return ''
    new = [path for path in candidates(found, own) if path not in warned]
    if not new:
        return ''
    target = f'{own[0]}/{own[1]}/'
    lines = [f'Not in the Fold Scope, so it will not survive this Task: {_shown(path)}. '
             f'Move it into {target} or /work/shared.' for path in new[:MAX_LINES]]
    warned.update(new[:MAX_LINES])
    if len(new) > MAX_LINES:
        lines.append(f'and {len(new) - MAX_LINES} more paths are not in the Fold Scope.')
    return '\n'.join(lines) + '\n'


def append_to_stdout(output, text):
    """Append notice text to the base64 `stdout` of a stored command output."""
    import base64
    data = base64.b64decode(output.get('stdout', ''))
    if data and not data.endswith(b'\n'):
        data += b'\n'
    output['stdout'] = base64.b64encode(data + text.encode('utf-8')).decode('ascii')


def read_listing(result):
    """Controller side: parse the helper's JSON, or None when it is unusable."""
    try:
        found = json.loads(result.stdout)
        if all(isinstance(found.get(key), list) for key in ('root', 'threads', 'duties')):
            return found
    except Exception:
        pass
    return None
