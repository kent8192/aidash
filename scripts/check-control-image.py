#!/usr/bin/env python3
"""Check the control image filesystems that `docker buildx --output type=local` exported.

Usage: check-control-image.py TARGETARCH=PATH [TARGETARCH=PATH ...]

For each Docker TARGETARCH (`amd64`, `arm64`) the image must carry the pinned
gVisor archive for its own architecture and no other (#394), and every Runner
module a shipped module imports must ship too, so the control process cannot
fail on a lazy import such as the Task Pod watch (#1731).
"""

import ast
import hashlib
import json
from pathlib import Path
import sys

RUNNER = Path(__file__).resolve().parent.parent / 'runner'
sys.path.insert(0, str(RUNNER))
from gvisor_installer import TARGET_ARCHES  # noqa: E402


def imported(source):
    names = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.ImportFrom) and node.module and not node.level:
            names.add(node.module.split('.')[0])
        elif isinstance(node, ast.Import):
            names.update(alias.name.split('.')[0] for alias in node.names)
    return names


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
    shipped = {path.stem: path for path in (root / 'opt/aidash').glob('*.py')}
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
