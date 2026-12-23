#!/usr/bin/env python3
"""Check the control image filesystems that `docker buildx --output type=local` exported.

Usage: check-control-image.py TARGETARCH=PATH [TARGETARCH=PATH ...]

For each Docker TARGETARCH (`amd64`, `arm64`) the image must carry the pinned
gVisor archive for its own architecture and no other (#394), and the Runner and
node guard as binaries for that architecture. The only Python module it ships
is `workload_enrol.py`, which must not import another Runner module (#2119).
"""

import ast
import hashlib
import json
from pathlib import Path
import sys

RUNNER = Path(__file__).resolve().parent.parent / 'runner'
TARGET_ARCHES = {'amd64': 'x86_64', 'arm64': 'aarch64'}
# e_machine of the ELF header.
MACHINES = {'amd64': 0x3E, 'arm64': 0xB7}
BINARIES = ('aidash-node-guard', 'aidash-runner')
MODULES = ['workload_enrol']


def imported(source):
    names = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.ImportFrom) and node.module and not node.level:
            names.add(node.module.split('.')[0])
        elif isinstance(node, ast.Import):
            names.update(alias.name.split('.')[0] for alias in node.names)
    return names


def machine(path):
    """The ELF e_machine of a little-endian binary, or None for anything else."""
    header = path.read_bytes()[:20] if path.is_file() else b''
    if len(header) < 20 or header[:4] != b'\x7fELF' or header[5] != 1:
        return None
    return int.from_bytes(header[18:20], 'little')


def check(target, root, pin=None):
    errors = []
    pin = pin or json.loads((RUNNER / 'gvisor.json').read_text())
    arch = TARGET_ARCHES[target]
    bundle = root / 'opt/aidash/gvisor' / pin['version']
    found = sorted(str(path.relative_to(bundle)) for path in bundle.rglob('*') if path.is_file())
    if found != [f'{arch}/gvisor.tar.bz2']:
        errors.append(f'{target}: expected only {arch}/gvisor.tar.bz2 in {bundle}, found {found}')
    else:
        digest = hashlib.sha256((bundle / arch / 'gvisor.tar.bz2').read_bytes()).hexdigest()
        if digest != pin['sha256'][arch]:
            errors.append(f'{target}: gVisor archive sha256 {digest} differs from the pin')
    for name in BINARIES:
        if machine(root / 'opt/aidash' / name) != MACHINES[target]:
            errors.append(f'{target}: /opt/aidash/{name} is not a {arch} ELF binary')
    shipped = {path.stem: path for path in (root / 'opt/aidash').rglob('*.py')}
    if sorted(shipped) != MODULES:
        errors.append(f'{target}: expected only the Python modules {MODULES}, found {sorted(shipped)}')
    local = {path.stem for path in RUNNER.glob('*.py')}
    for name, path in sorted(shipped.items()):
        missing = sorted((imported(path.read_text()) & local) - set(shipped))
        if missing:
            errors.append(f'{target}: /opt/aidash/{name}.py imports unshipped {missing}')
    return errors


def main(arguments):
    if not arguments:
        raise SystemExit(__doc__)
    errors = []
    for argument in arguments:
        target, _, path = argument.partition('=')
        if target not in TARGET_ARCHES or not path:
            raise SystemExit(f'expected TARGETARCH=PATH, got {argument!r}')
        errors += check(target, Path(path))
    for error in errors:
        print(error, file=sys.stderr)
    return 1 if errors else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
