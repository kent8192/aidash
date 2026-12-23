"""Real 2-mount tmpfs EXDEV and ENOSPC verification against the Rust aidash-pod-helper binary.

Run inside a Linux container with:
  - /helper bound to the built aidash-pod-helper binary
  - --tmpfs /scratch-system:rw,nodev,nosuid,size=8m
  - --tmpfs /scratch-system/scratch:rw,nodev,nosuid,size=1m
  - AIDASH_POD_UID=pod AIDASH_PROCESS_LIMIT=128
"""
import base64
import json
import os
from pathlib import Path
import subprocess
import uuid

HELPER = os.environ.get('AIDASH_POD_HELPER', '/helper')
STATE = Path('/scratch-system')
SCRATCH = STATE / 'scratch'


def files(op, **query):
    result = subprocess.run(
        [HELPER, 'files', op, 'pod'],
        input=json.dumps(query).encode(),
        capture_output=True,
        timeout=15,
    )
    assert result.returncode == 0, (op, result.stderr.decode(errors='replace'))
    return json.loads(result.stdout)


def main():
    assert SCRATCH.stat().st_dev != STATE.stat().st_dev, (
        'staging and destination must be on separate mounts to exercise real EXDEV'
    )
    dest = SCRATCH / 'sample'
    dest.write_bytes(b'original')

    # Multi-chunk staged write must leave destination untouched until final=True,
    # then atomically publish across distinct mounts (EXDEV fallback).
    query = dict(path='sample', run_id='run', offset=0, final=False, data=base64.b64encode(b'abc\n').decode())
    assert files('write', **query) == {'result': {'size': 4}}
    assert dest.read_bytes() == b'original'
    assert files('write', **dict(query, offset=4, final=True)) == {'result': {'size': 8}}
    assert dest.read_bytes() == b'abc\nabc\n'

    # Read and patch across mounts, plus symlink traversal confinement.
    read_reply = files('read', path='sample', offset=2, limit=3)['result']
    assert base64.b64decode(read_reply['data']) == b'c\na'

    (SCRATCH / 'alias').symlink_to(STATE)
    for bad_path in ('alias/file', '../file', '/file', 'a//x', 'alias'):
        assert files('write', **dict(query, path=bad_path, final=True))['error']['code'] == 'invalid_path'

    patch = dict(
        claim_id=str(uuid.uuid4()),
        run_id='exdev',
        apply=True,
        patch='*** Begin Patch\n*** Update File: sample\n@@\n-abc\n+new\n*** End Patch',
    )
    assert files('patch', **patch)['result']['changed'] == ['sample']
    assert dest.read_bytes() == b'new\nabc\n'

    # Staging mount (8 MiB) has room while destination mount (1 MiB) runs out of space:
    # destination write fails with scratch_disk_full and preserves prior file bytes.
    one_mib = base64.b64encode(bytes(1 << 20)).decode()
    first = files('write', path='sample', run_id='enospc', offset=0, final=False, data=one_mib)
    assert first == {'result': {'size': 1 << 20}}
    second = files('write', path='sample', run_id='enospc', offset=1 << 20, final=True, data=one_mib)
    assert second['error']['code'] == 'scratch_disk_full', second
    assert dest.read_bytes() == b'new\nabc\n'
    print('aidash-pod-helper real 2-mount EXDEV and ENOSPC preservation passed')


if __name__ == '__main__':
    main()
